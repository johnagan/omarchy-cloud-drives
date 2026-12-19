//! Runs rclone: one engine `rclone rcd` for mounts, plus one short-lived `rclone rcd` per running sync.

use crate::daemon::types::{Drive, RemoteInfo, SyncWorker};
use crate::daemon::{Daemon, DaemonState};
use crate::rc::{RcClient, RcError};
use crate::{log_error, log_info, log_warn, paths, providers, util};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;

impl Daemon {
    pub async fn start_worker(&self, fid: &str) -> Result<Arc<SyncWorker>, String> {
        let sock = paths::sync_socket(fid);
        let _ = fs::remove_file(&sock);
        let rcc = RcClient::new(sock.clone());
        let child = self.launch_rcd(&sock, &rcc, &[]).await?;
        let worker = Arc::new(SyncWorker {
            proc: AsyncMutex::new(child),
            rcc,
        });
        self.workers
            .lock()
            .unwrap()
            .insert(fid.to_string(), Arc::clone(&worker));
        Ok(worker)
    }

    pub async fn stop_worker(&self, fid: &str) {
        let worker = self.workers.lock().unwrap().remove(fid);
        if let Some(w) = worker {
            let mut proc = w.proc.lock().await;
            if proc.try_wait().ok().flatten().is_none() {
                if let Some(pid) = proc.id() {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                }
                if tokio::time::timeout(Duration::from_secs(5), proc.wait())
                    .await
                    .is_err()
                {
                    let _ = proc.kill().await;
                    let _ = proc.wait().await;
                }
            }
        }
        let _ = fs::remove_file(paths::sync_socket(fid));
    }

    /// Gracefully stop a running bisync with SIGINT so its listings are preserved.
    pub async fn cancel_sync(&self, fid: &str, wait_secs: f64) {
        loop {
            let stopping = {
                let mut st = self.state.lock().unwrap();
                match st.folders.get_mut(fid) {
                    Some(f) if f.stopping => true,
                    Some(f) => {
                        f.stopping = true;
                        false
                    }
                    None => return,
                }
            };
            if stopping {
                tokio::time::sleep(Duration::from_millis(100)).await;
            } else {
                break;
            }
        }

        let job_id = {
            let st = self.state.lock().unwrap();
            st.folders.get(fid).map(|f| f.job_id).unwrap_or(0)
        };
        let worker = self.workers.lock().unwrap().get(fid).cloned();
        if job_id != 0
            && let Some(w) = worker
        {
            let mut proc = w.proc.lock().await;
            if proc.try_wait().ok().flatten().is_none() {
                if let Some(pid) = proc.id() {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGINT);
                    }
                }
                if tokio::time::timeout(Duration::from_secs_f64(wait_secs), proc.wait())
                    .await
                    .is_err()
                {
                    log_warn!("sync {fid} did not wind down; ending its rclone");
                }
            }
        }

        {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.job_id = 0;
                f.progress.clear();
                f.moving.clear();
            }
        }
        self.stop_worker(fid).await;
        {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.stopping = false;
            }
        }
    }

    pub async fn supervise_engine(self: Arc<Self>) {
        let mut delay = 1.0f64;
        while !self.is_stopping() {
            let has_bin = {
                let mut st = self.state.lock().unwrap();
                if st.rclone_bin.is_none() {
                    st.rclone_bin = util::which("rclone");
                }
                st.rclone_bin.is_some()
            };
            if !has_bin {
                {
                    let mut st = self.state.lock().unwrap();
                    st.engine_state = "missing".to_string();
                    st.engine_error = "rclone is not installed (sudo pacman -S rclone)".to_string();
                }
                self.mark();
                self.sleep_or_stop(15.0).await;
                continue;
            }

            match self.start_engine().await {
                Ok(()) => {}
                Err(e) => {
                    {
                        let mut st = self.state.lock().unwrap();
                        st.engine_state = "error".to_string();
                        st.engine_error = util::clean_error(&e, 300);
                    }
                    log_error!("rclone failed to start: {e}");
                    self.mark();
                    self.sleep_or_stop(delay).await;
                    delay = (delay * 2.0).min(60.0);
                    continue;
                }
            }

            delay = 1.0;
            {
                let mut st = self.state.lock().unwrap();
                st.engine_state = "running".to_string();
                st.engine_error.clear();
            }
            self.mark();

            self.after_engine_start().await;

            // Wait until the engine exits or stop is requested
            let exit_code = loop {
                if self.is_stopping() {
                    return;
                }
                let done = {
                    let mut eng = self.engine.lock().await;
                    match eng.as_mut() {
                        Some(child) => match child.try_wait() {
                            Ok(Some(status)) => Some(status.code()),
                            Ok(None) => None,
                            Err(_) => Some(None),
                        },
                        None => Some(None),
                    }
                };
                if let Some(code) = done {
                    break code;
                }
                self.sleep_or_stop(0.25).await;
            };

            if self.is_stopping() {
                return;
            }
            log_warn!("rclone exited unexpectedly ({exit_code:?}); restarting");
            {
                let mut st = self.state.lock().unwrap();
                st.engine_state = "restarting".to_string();
                Self::on_engine_lost_locked(&mut st);
            }
            self.mark();
            self.sleep_or_stop(1.0).await;
        }
    }

    async fn start_engine(&self) -> Result<(), String> {
        let sock = paths::rclone_socket();
        if let Some(parent) = sock.parent() {
            let _ = paths::ensure_private_dir(parent);
        }
        if sock.exists() {
            if self.rcc.ping(Duration::from_secs(1)).await {
                let _ = self.rc("core/quit", json!({}), 3.0, None).await;
                for _ in 0..50 {
                    if !sock.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            let _ = fs::remove_file(&sock);
        }

        let child = self
            .launch_rcd(
                &sock,
                &self.rcc,
                &[
                    "--rc-job-expire-duration=10m",
                    "--rc-job-expire-interval=1m",
                    "--log-file-max-size=5M",
                    "--log-file-max-backups=1",
                ],
            )
            .await?;

        *self.engine.lock().await = Some(child);

        if let Ok(ver) = self.rc("core/version", json!({}), 5.0, None).await
            && let Some(v) = ver.get("version").and_then(Value::as_str)
        {
            self.state.lock().unwrap().rclone_version = v.to_string();
        }
        if let Ok(cp) = self.rc("config/paths", json!({}), 5.0, None).await
            && let Some(c) = cp.get("config").and_then(Value::as_str)
        {
            self.state.lock().unwrap().rclone_config_path = c.to_string();
        }
        let ver = self.state.lock().unwrap().rclone_version.clone();
        log_info!("rclone {ver} ready");
        Ok(())
    }

    async fn launch_rcd(
        &self,
        sock: &Path,
        rcc: &RcClient,
        extra: &[&str],
    ) -> Result<Child, String> {
        let rclone_bin = self
            .state
            .lock()
            .unwrap()
            .rclone_bin
            .clone()
            .ok_or_else(|| "rclone is not installed".to_string())?;

        let log_path = paths::rclone_log();
        if let Some(parent) = log_path.parent() {
            let _ = paths::ensure_private_dir(parent);
        }
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)
            .map_err(|e| format!("cannot open {}: {e}", log_path.display()))?;

        let parent_pid = unsafe { libc::getpid() };
        let mut cmd = Command::new(&rclone_bin);
        cmd.args([
            "rcd",
            &format!("--rc-addr=unix://{}", sock.display()),
            "--rc-no-auth",
            &format!("--log-file={}", log_path.display()),
            "--log-level=INFO",
            "--ask-password=false",
            "--stats=0",
            "--fast-list",
            "--transfers=4",
            "--checkers=8",
            "--timeout=60s",
            "--contimeout=15s",
            "--low-level-retries=5",
            "--use-mmap",
        ])
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));

        unsafe {
            cmd.pre_exec(move || util::set_pdeathsig(parent_pid));
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn rclone: {e}"))?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                let tail = util::tail_lines(&log_path, 3, 256 * 1024).join(" ");
                return Err(format!("rclone exited during startup: {tail}"));
            }
            if sock.exists() && rcc.ping(Duration::from_secs(1)).await {
                return Ok(child);
            }
            if tokio::time::Instant::now() > deadline {
                let _ = child.kill().await;
                return Err("rclone did not start in time".to_string());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn after_engine_start(self: &Arc<Self>) {
        self.load_remotes().await;
        let names: Vec<String> = self.state.lock().unwrap().drives.keys().cloned().collect();
        for name in names {
            let d = Arc::clone(self);
            tokio::spawn(async move {
                d.reconcile_drive(&name, true, false).await;
            });
        }
    }

    fn on_engine_lost_locked(st: &mut DaemonState) {
        for d in st.drives.values_mut() {
            if matches!(
                d.mount_state.as_str(),
                "mounted" | "mounting" | "unmounting"
            ) {
                d.mount_state = "off".to_string();
                d.retry_at = 0.0;
            }
        }
    }

    pub fn rclone_conf_signature_of(st: &DaemonState) -> Option<(i64, u64)> {
        if st.rclone_config_path.is_empty() {
            return None;
        }
        fs::metadata(&st.rclone_config_path)
            .ok()
            .map(|m| (m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.size()))
    }

    pub async fn load_remotes(self: &Arc<Self>) {
        let dump = match self.rc("config/dump", json!({}), 15.0, None).await {
            Ok(v) => v,
            Err(e) => {
                log_warn!("could not read rclone config: {e}");
                return;
            }
        };
        let Some(map) = dump.as_object() else {
            return;
        };

        let mut remotes: HashMap<String, RemoteInfo> = HashMap::new();
        for (name, val) in map {
            let Some(conf) = val.as_object() else {
                continue;
            };
            // Only derived, non-secret facts are kept; tokens and passwords stay inside rclone
            let rtype = conf
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let custom_client = conf
                .get("client_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            remotes.insert(
                name.clone(),
                RemoteInfo {
                    rtype,
                    provider: providers::detect(conf),
                    warnings: providers::remote_warnings(conf),
                    custom_client,
                },
            );
        }

        {
            let mut st = self.state.lock().unwrap();
            st.rclone_conf_sig = Self::rclone_conf_signature_of(&st);
            let mut changed = false;
            for name in remotes.keys() {
                if !st.cfg.remotes.contains_key(name) {
                    st.cfg.remotes.insert(name.clone(), Default::default());
                    changed = true;
                }
                if !st.drives.contains_key(name) {
                    st.drives.insert(name.clone(), Drive::new(name.clone()));
                }
            }
            st.drives.retain(|name, d| {
                remotes.contains_key(name)
                    || !matches!(d.mount_state.as_str(), "off" | "error" | "waiting")
            });
            st.remotes = remotes;
            if changed {
                Self::save_cfg_locked(&st);
            }
        }
        self.rebuild_folders();
        self.mark();
    }

    pub async fn terminate_engine(&self) {
        let mut eng = self.engine.lock().await;
        if let Some(ref mut child) = *eng
            && child.try_wait().ok().flatten().is_none()
            && let Some(pid) = child.id()
        {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }

    pub async fn is_worker_alive(&self, fid: &str) -> bool {
        let w = self.workers.lock().unwrap().get(fid).cloned();
        match w {
            Some(worker) => worker.proc.lock().await.try_wait().ok().flatten().is_none(),
            None => false,
        }
    }

    pub async fn rc_worker(
        &self,
        fid: &str,
        method: &str,
        params: Value,
        timeout_secs: f64,
    ) -> Result<Value, RcError> {
        let w = self
            .workers
            .lock()
            .unwrap()
            .get(fid)
            .cloned()
            .ok_or_else(|| RcError::unavailable("sync worker not running"))?;
        self.rc(method, params, timeout_secs, Some(&w.rcc)).await
    }
}
