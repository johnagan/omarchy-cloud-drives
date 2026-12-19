//! `cloud-drives daemon`: the background service managing rclone mounts, two-way bisync,
//! inotify watches, cloud change probes, and the authenticated Unix socket for the bar widget & CLI.

pub mod accounts;
pub mod browsing;
pub mod commands;
pub mod engine;
pub mod fsops;
pub mod mounts;
pub mod periodic;
pub mod probing;
pub mod state;
pub mod syncing;
pub mod types;
pub mod watching;

use crate::cloud_changes::Account;
use crate::config::{Config, RemoteConfig, SavedState};
use crate::filters::Matcher;
use crate::inotify::Inotify;
use crate::rc::{RcClient, RcError};
use crate::recent::RecentFile;
use crate::{config, log_error, log_info, log_warn, logging, paths, providers, util};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore};
use types::{
    AuthState, ClientTx, Drive, Folder, RemoteInfo, SyncWorker, TransfersState, batch_result,
};

pub struct DaemonState {
    pub cfg: Config,
    pub st: SavedState,
    pub rclone_bin: Option<PathBuf>,
    pub engine_state: String,
    pub engine_error: String,
    pub rclone_version: String,
    pub rclone_config_path: String,
    pub rclone_conf_sig: Option<(i64, u64)>,
    pub remotes: HashMap<String, RemoteInfo>,
    pub drives: HashMap<String, Drive>,
    pub folders: HashMap<String, Folder>,
    pub clients: HashMap<u64, ClientTx>,
    pub next_client_id: u64,
    pub online: bool,
    pub transfers: TransfersState,
    pub recent: Vec<RecentFile>,
    pub recent_at: f64,
    pub recent_due: f64,
    pub recent_groups: HashMap<String, (f64, Vec<RecentFile>)>,
    pub recent_stale: HashSet<String>,
    pub auth: AuthState,
    pub wd: HashMap<i32, (String, String)>,
    pub folder_wds: HashMap<String, HashSet<i32>>,
    pub last_state_line: String,
    pub boot_offset: f64,
    pub notified: HashMap<String, f64>,
    pub backups_pruned: f64,
    pub backups_stale: bool,
    pub backup_files: usize,
    pub filters_sig: Option<(u64, u64, i64, i64)>,
    pub global_filters: String,
    pub global_md5: String,
    pub legacy_filters_md5: String,
    pub matchers: HashMap<String, (String, Matcher)>,
    pub rc_batch: bool,
    pub looked_at: f64,
    pub cloud_accounts: HashMap<String, Arc<Account>>,
}

pub struct Daemon {
    pub state: Mutex<DaemonState>,
    pub rcc: RcClient,
    pub engine: AsyncMutex<Option<Child>>,
    pub workers: Mutex<HashMap<String, Arc<SyncWorker>>>,
    pub auth_proc: AsyncMutex<Option<Child>>,
    pub inotify: Mutex<Option<Arc<Inotify>>>,
    pub cloud_slots: Arc<Semaphore>,
    pub dirty: Notify,
    pub wake: Notify,
    pub tick_now: Notify,
    pub stop: Notify,
    pub stopping: AtomicBool,
}

impl Daemon {
    pub fn new() -> Result<Arc<Self>, String> {
        let cfg = config::load()?;
        let st = config::load_state();
        let inner = DaemonState {
            cfg,
            st,
            rclone_bin: util::which("rclone"),
            engine_state: "starting".to_string(),
            engine_error: String::new(),
            rclone_version: String::new(),
            rclone_config_path: String::new(),
            rclone_conf_sig: None,
            remotes: HashMap::new(),
            drives: HashMap::new(),
            folders: HashMap::new(),
            clients: HashMap::new(),
            next_client_id: 1,
            online: util::has_default_route(),
            transfers: TransfersState::default(),
            recent: Vec::new(),
            recent_at: 0.0,
            recent_due: 0.0,
            recent_groups: HashMap::new(),
            recent_stale: HashSet::new(),
            auth: AuthState::default(),
            wd: HashMap::new(),
            folder_wds: HashMap::new(),
            last_state_line: String::new(),
            boot_offset: util::boottime_offset(),
            notified: HashMap::new(),
            backups_pruned: 0.0,
            backups_stale: true,
            backup_files: 0,
            filters_sig: None,
            global_filters: String::new(),
            global_md5: String::new(),
            legacy_filters_md5: String::new(),
            matchers: HashMap::new(),
            rc_batch: true,
            looked_at: f64::NEG_INFINITY,
            cloud_accounts: HashMap::new(),
        };
        Ok(Arc::new(Self {
            state: Mutex::new(inner),
            rcc: RcClient::new(paths::rclone_socket()),
            engine: AsyncMutex::new(None),
            workers: Mutex::new(HashMap::new()),
            auth_proc: AsyncMutex::new(None),
            inotify: Mutex::new(None),
            cloud_slots: Arc::new(Semaphore::new(2)),
            dirty: Notify::new(),
            wake: Notify::new(),
            tick_now: Notify::new(),
            stop: Notify::new(),
            stopping: AtomicBool::new(false),
        }))
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    pub fn request_stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stop.notify_waiters();
        self.dirty.notify_waiters();
        self.wake.notify_waiters();
        self.tick_now.notify_waiters();
    }

    pub fn mark(&self) {
        self.dirty.notify_one();
        self.wake.notify_one();
    }

    pub fn wake_scheduler(&self) {
        self.wake.notify_one();
    }

    pub async fn sleep_or_stop(&self, secs: f64) {
        if self.is_stopping() {
            return;
        }
        let dur = Duration::from_secs_f64(secs.max(0.0));
        tokio::select! {
            _ = tokio::time::sleep(dur) => {}
            _ = self.stop.notified() => {}
        }
    }

    pub async fn rc(
        &self,
        method: &str,
        params: Value,
        timeout_secs: f64,
        client: Option<&RcClient>,
    ) -> Result<Value, RcError> {
        let cli = client.unwrap_or(&self.rcc);
        cli.call(method, params, Duration::from_secs_f64(timeout_secs))
            .await
    }

    pub async fn rc_batch(
        &self,
        calls: Vec<(&str, Value)>,
        timeout_secs: f64,
    ) -> Result<Vec<Result<Value, RcError>>, RcError> {
        let use_batch = self.state.lock().unwrap().rc_batch;
        if use_batch {
            let inputs: Vec<Value> = calls
                .iter()
                .map(|(method, p)| {
                    let mut map = p.as_object().cloned().unwrap_or_default();
                    map.insert("_path".to_string(), Value::String((*method).to_string()));
                    Value::Object(map)
                })
                .collect();
            match self
                .rc(
                    "job/batch",
                    json!({ "concurrency": 1, "inputs": inputs }),
                    timeout_secs,
                    None,
                )
                .await
            {
                Ok(res) => {
                    if let Some(arr) = res.get("results").and_then(Value::as_array)
                        && arr.len() == calls.len()
                    {
                        return Ok(arr.iter().cloned().map(batch_result).collect());
                    }
                }
                Err(e) if e.status == 404 => {
                    self.state.lock().unwrap().rc_batch = false;
                }
                Err(e) => return Err(e),
            }
        }
        let mut out = Vec::with_capacity(calls.len());
        for (method, p) in calls {
            out.push(self.rc(method, p, timeout_secs, None).await);
        }
        Ok(out)
    }

    pub async fn fs<F, R>(&self, f: F, timeout_secs: f64) -> Result<R, String>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let handle = tokio::task::spawn_blocking(f);
        match tokio::time::timeout(Duration::from_secs_f64(timeout_secs), handle).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(e)) => Err(format!("task failed: {e}")),
            Err(_) => Err("timed out".to_string()),
        }
    }

    /// Send a desktop notification with fixed text only (never include paths/secrets in argv).
    pub fn notify(&self, key: &str, summary: &str, body: &str, urgency: &str) {
        let should_send = {
            let mut st = self.state.lock().unwrap();
            if !st.cfg.notifications {
                return;
            }
            let now = util::now_unix();
            if now - st.notified.get(key).copied().unwrap_or(0.0) < 600.0 {
                return;
            }
            st.notified.insert(key.to_string(), now);
            true
        };
        if !should_send {
            return;
        }
        let Some(bin) = util::which("notify-send") else {
            return;
        };
        let summary = summary.to_string();
        let body = body.to_string();
        let urgency = urgency.to_string();
        tokio::spawn(async move {
            let mut cmd = Command::new(bin);
            cmd.args([
                "-a",
                paths::APP_NAME,
                "-u",
                &urgency,
                "-i",
                "folder-cloud",
                &summary,
                &body,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
            }
        });
    }

    pub fn save_cfg_locked(st: &DaemonState) {
        if let Err(e) = config::save(&st.cfg) {
            log_warn!("could not save config: {e}");
        }
    }

    pub fn mount_root_of(st: &DaemonState) -> PathBuf {
        paths::expand(&st.cfg.mount_root)
    }

    pub fn local_root_of(st: &DaemonState) -> PathBuf {
        paths::expand(&st.cfg.local_root)
    }

    pub fn cloud_root_of(st: &DaemonState) -> PathBuf {
        let mr = Self::mount_root_of(st);
        let lr = Self::local_root_of(st);
        let home = paths::expand("~");
        if let (Some(mp), Some(lp)) = (mr.parent(), lr.parent())
            && mp == lp
            && mp != home
            && mp != Path::new("/")
        {
            return mp.to_path_buf();
        }
        mr
    }

    pub fn desired_mount_point_of(st: &DaemonState, name: &str) -> PathBuf {
        if let Some(rc) = st.cfg.remotes.get(name)
            && let Some(ref mp) = rc.mount_path
            && !mp.is_empty()
        {
            return paths::expand(mp);
        }
        Self::mount_root_of(st).join(name)
    }

    pub fn remote_cfg_mut<'a>(st: &'a mut DaemonState, name: &str) -> &'a mut RemoteConfig {
        st.cfg.remotes.entry(name.to_string()).or_default()
    }

    pub fn shared_client_note_of(st: &DaemonState, name: &str) -> String {
        let Some(r) = st.remotes.get(name) else {
            return String::new();
        };
        if !providers::has_client_guide(&r.rtype) || r.custom_client {
            return String::new();
        }
        if r.rtype == "drive" {
            "Google is rejecting rclone's shared client ID (its quota, shared by every rclone user, is used up). Set up your own client ID to fix this for good.".to_string()
        } else {
            format!(
                "rclone's built-in {} app is shared by every rclone user and is being rate-limited. Set up your own to fix this for good.",
                r.provider.name
            )
        }
    }

    pub async fn run(self: Arc<Self>) -> i32 {
        let _ = paths::ensure_private_dir(&paths::state_dir());
        let _ = paths::ensure_private_dir(&paths::backup_root());
        config::ensure_filters();

        {
            let d = Arc::clone(&self);
            tokio::spawn(async move { d.ensure_local_root().await });
        }

        {
            let mut st = self.state.lock().unwrap();
            st.filters_sig = self.filters_signature();
            Self::read_global_filters_locked(&mut st);
            st.legacy_filters_md5 = st.st.filters_md5.clone();
            st.st.filters_md5 = st.global_md5.clone();
        }

        self.init_inotify();
        self.rebuild_folders();

        let listener = match self.start_server() {
            Ok(l) => l,
            Err(e) => {
                log_error!("failed to start socket server: {e}");
                return 1;
            }
        };
        log_info!(
            "{} {} listening on {}",
            paths::APP,
            paths::VERSION,
            paths::daemon_socket().display()
        );

        // Spawn accept loop
        let accept_task = {
            let d = Arc::clone(&self);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        res = listener.accept() => {
                            match res {
                                Ok((stream, _)) => {
                                    let d2 = Arc::clone(&d);
                                    tokio::spawn(async move { d2.handle_client(stream).await });
                                }
                                Err(e) => {
                                    if d.is_stopping() {
                                        break;
                                    }
                                    log_warn!("accept error: {e}");
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                            }
                        }
                        _ = d.stop.notified() => break,
                    }
                }
            })
        };

        let engine_task = {
            let d = Arc::clone(&self);
            tokio::spawn(async move { d.supervise_engine().await })
        };
        let ticker_task = {
            let d = Arc::clone(&self);
            tokio::spawn(async move { d.ticker().await })
        };
        let scheduler_task = {
            let d = Arc::clone(&self);
            tokio::spawn(async move { d.scheduler().await })
        };
        let broadcaster_task = {
            let d = Arc::clone(&self);
            tokio::spawn(async move { d.broadcaster().await })
        };
        let slow_task = {
            let d = Arc::clone(&self);
            tokio::spawn(async move { d.slow_loop().await })
        };

        // Signal handling: SIGTERM, SIGINT -> stop; SIGHUP -> reload
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();

        loop {
            if self.is_stopping() {
                break;
            }
            tokio::select! {
                _ = self.stop.notified() => break,
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.request_stop();
                    break;
                }
                _ = async {
                    if let Some(ref mut s) = sigint {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.request_stop();
                    break;
                }
                _ = async {
                    if let Some(ref mut s) = sighup {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let d = Arc::clone(&self);
                    tokio::spawn(async move { d.reload().await });
                }
            }
        }

        log_info!("shutting down");
        accept_task.abort();
        self.shutdown().await;
        for t in [engine_task, ticker_task, scheduler_task, broadcaster_task, slow_task] {
            t.abort();
        }
        let _ = fs::remove_file(paths::daemon_socket());
        0
    }

    pub async fn ensure_local_root(&self) {
        let lr = {
            let st = self.state.lock().unwrap();
            Self::local_root_of(&st)
        };
        let lr_clone = lr.clone();
        if let Err(e) = self
            .fs(move || fs::create_dir_all(&lr_clone), 5.0)
            .await
            .and_then(|r| r.map_err(|e| e.to_string()))
        {
            log_warn!("could not create {}: {e}", lr.display());
        }
    }

    pub async fn reload(self: Arc<Self>) {
        let was_offline = {
            let mut st = self.state.lock().unwrap();
            let prev = st.cfg.work_offline;
            if let Ok(new_cfg) = config::load() {
                st.cfg = new_cfg;
            }
            prev
        };
        self.load_remotes().await;
        self.rebuild_folders();
        let names: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            if was_offline && !st.cfg.work_offline {
                self.back_online_locked(&mut st);
            }
            st.drives.keys().cloned().collect()
        };
        for name in names {
            let d = Arc::clone(&self);
            tokio::spawn(async move {
                d.reconcile_drive(&name, false, false).await;
            });
        }
        self.mark();
    }

    fn start_server(&self) -> std::io::Result<UnixListener> {
        paths::ensure_runtime_dir()?;
        let sock_path = paths::daemon_socket();
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    async fn shutdown(self: &Arc<Self>) {
        let active_fids: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.folders
                .values()
                .filter(|f| f.job_id != 0)
                .map(|f| f.id.clone())
                .collect()
        };
        let mut cancel_handles = Vec::new();
        for fid in active_fids {
            let d = Arc::clone(self);
            cancel_handles.push(tokio::spawn(async move {
                d.cancel_sync(&fid, 45.0).await;
            }));
        }
        for h in cancel_handles {
            let _ = h.await;
        }

        let worker_fids: Vec<String> = self.workers.lock().unwrap().keys().cloned().collect();
        for fid in worker_fids {
            self.stop_worker(&fid).await;
        }

        let (running, mounted_points) = {
            let st = self.state.lock().unwrap();
            let pts: Vec<String> = st
                .drives
                .values()
                .filter(|d| d.mount_state == "mounted")
                .map(|d| d.mount_point.clone())
                .collect();
            (st.engine_state == "running", pts)
        };
        if running {
            for mp in mounted_points {
                if self
                    .rc("mount/unmount", json!({ "mountPoint": mp }), 15.0, None)
                    .await
                    .is_err()
                {
                    self.lazy_unmount(&mp).await;
                }
            }
            let _ = self.rc("core/quit", json!({}), 5.0, None).await;
        }

        let mut eng = self.engine.lock().await;
        if let Some(ref mut child) = *eng
            && child.try_wait().ok().flatten().is_none()
            && tokio::time::timeout(Duration::from_secs(10), child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
        }
        self.persist_all_folders();
    }
}

pub fn run_main(verbose: bool) -> i32 {
    if let Err(e) = paths::ensure_runtime_dir() {
        eprintln!("{}: {e}", paths::APP);
        return 1;
    }
    let lock_file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(paths::daemon_lock())
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}: {e}", paths::APP);
            return 1;
        }
    };
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        eprintln!("{} daemon is already running", paths::APP);
        return 0;
    }

    logging::init(verbose);

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{}: failed to start runtime: {e}", paths::APP);
            return 1;
        }
    };

    let code = rt.block_on(async move {
        let daemon = match Daemon::new() {
            Ok(d) => d,
            Err(e) => {
                log_error!("{e}");
                eprintln!("{}: {e}", paths::APP);
                return 1;
            }
        };
        daemon.run().await
    });
    drop(lock_file);
    code
}
