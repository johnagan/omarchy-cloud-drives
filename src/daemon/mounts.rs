//! Streaming drives: mounting, unmounting, waiting on uploads.

use crate::daemon::fsops;
use crate::daemon::types::{MOUNT_TIMEOUT, UserError};
use crate::daemon::{Daemon, DaemonState};
use crate::{log_debug, log_info, log_warn, util};
use serde_json::{Map, Value, json};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

impl Daemon {
    pub fn wants_mount_of(st: &DaemonState, name: &str) -> bool {
        st.cfg
            .remotes
            .get(name)
            .is_some_and(|rc| rc.is_stream() && rc.is_enabled())
            && st.remotes.contains_key(name)
            && !st.cfg.work_offline
    }

    pub async fn reconcile_drive(self: &Arc<Self>, name: &str, force: bool, wait: bool) {
        let lock = {
            let st = self.state.lock().unwrap();
            if st.engine_state != "running" {
                return;
            }
            match st.drives.get(name) {
                Some(d) => Arc::clone(&d.lock),
                None => return,
            }
        };

        let _guard = if wait {
            lock.lock().await
        } else {
            match lock.try_lock() {
                Ok(g) => g,
                Err(_) => return,
            }
        };

        let now = util::now_unix();
        let (want, mstate, mpoint, retry_at, target) = {
            let st = self.state.lock().unwrap();
            let Some(d) = st.drives.get(name) else {
                return;
            };
            (
                Self::wants_mount_of(&st, name),
                d.mount_state.clone(),
                d.mount_point.clone(),
                d.retry_at,
                Self::desired_mount_point_of(&st, name)
                    .to_string_lossy()
                    .into_owned(),
            )
        };

        if want {
            if mstate == "mounted" && mpoint != target {
                if let Err(e) = self.unmount_drive(name, false).await {
                    let mut st = self.state.lock().unwrap();
                    if let Some(d) = st.drives.get_mut(name) {
                        d.error = format!("Not moved to {target} yet: {e}");
                    }
                    self.mark();
                    return;
                }
            }
            let cur_state = {
                let st = self.state.lock().unwrap();
                st.drives
                    .get(name)
                    .map(|d| d.mount_state.clone())
                    .unwrap_or_default()
            };
            if cur_state == "mounted" {
                return;
            }
            if cur_state == "foreign" && !force {
                return;
            }
            if !force && retry_at > now {
                return;
            }
            self.mount_drive(name).await;
        } else if mstate == "mounted" {
            if !force && retry_at > now {
                return;
            }
            if let Err(e) = self.unmount_drive(name, false).await {
                let mut st = self.state.lock().unwrap();
                if let Some(d) = st.drives.get_mut(name) {
                    d.error = e.message;
                    d.error_kind = e.code;
                    d.retry_at = util::now_unix() + 30.0;
                }
                self.mark();
            }
        } else if matches!(mstate.as_str(), "error" | "waiting" | "foreign") {
            {
                let mut st = self.state.lock().unwrap();
                if let Some(d) = st.drives.get_mut(name) {
                    d.mount_state = "off".to_string();
                    d.error.clear();
                    d.error_kind.clear();
                }
            }
            self.mark();
        }
    }

    async fn mount_drive(self: &Arc<Self>, name: &str) {
        let (mp, label, cache_max_size_gb, cache_max_age, cache_min_free_gb, filter_rules) = {
            let mut st = self.state.lock().unwrap();
            let mp = Self::desired_mount_point_of(&st, name)
                .to_string_lossy()
                .into_owned();
            let label = st
                .cfg
                .remotes
                .get(name)
                .and_then(|rc| rc.label.clone())
                .unwrap_or_else(|| name.to_string());
            let cms = st.cfg.cache_max_size_gb;
            let cma = st.cfg.cache_max_age.clone();
            let cmf = st.cfg.cache_min_free_gb;
            let (folder_mode, folder_selection) = st
                .cfg
                .remotes
                .get(name)
                .map(|rc| (rc.folder_mode().to_string(), rc.folder_selection.clone()))
                .unwrap_or_else(|| ("all".to_string(), Vec::new()));
            if let Some(d) = st.drives.get_mut(name) {
                d.mount_state = "mounting".to_string();
                d.error.clear();
                d.error_kind.clear();
            }
            let filter_rules: Vec<String> = match folder_mode.as_str() {
                "include" if !folder_selection.is_empty() => {
                    let mut rules: Vec<String> = folder_selection
                        .iter()
                        .map(|p| format!("+ /{p}/**"))
                        .collect();
                    rules.push("- **".to_string());
                    rules
                }
                "exclude" if !folder_selection.is_empty() => folder_selection
                    .iter()
                    .map(|p| format!("- /{p}/**"))
                    .collect(),
                _ => Vec::new(),
            };
            (mp, label, cms, cma, cmf, filter_rules)
        };

        self.mark();

        let mp_k = mp.clone();
        let kpath = match self.fs(move || fsops::kernel_path(&mp_k), 5.0).await {
            Ok(k) => k,
            Err(_) => {
                self.mount_failed(name, "The mount folder did not respond", "other", true);
                return;
            }
        };

        let existing = util::read_mountinfo().get(&kpath).cloned();
        if let Some(entry) = existing {
            let mp_p = mp.clone();
            let alive = self
                .fs(move || fsops::probe(&mp_p), 3.0)
                .await
                .unwrap_or(false);
            if alive {
                let src = if entry.source.is_empty() {
                    entry.fstype
                } else {
                    entry.source
                };
                {
                    let mut st = self.state.lock().unwrap();
                    if let Some(d) = st.drives.get_mut(name) {
                        d.mount_state = "foreign".to_string();
                        d.error_kind = "foreign".to_string();
                        d.error = format!("Already mounted by another program ({src})");
                    }
                }
                self.mark();
                return;
            }
            log_info!("clearing stale mount at {mp}");
            self.lazy_unmount(&kpath).await;
        }

        let mp_prep = mp.clone();
        match self.fs(move || fsops::prepare_mount_point(&mp_prep), 10.0).await {
            Ok(Ok(())) => {}
            Ok(Err(ue)) => {
                self.mount_failed(name, &ue.message, "other", false);
                return;
            }
            Err(_) => {
                self.mount_failed(name, "The mount folder did not respond", "other", true);
                return;
            }
        }

        let fs_name = format!("{name}:");
        let info = match self
            .rc(
                "operations/fsinfo",
                json!({ "fs": fs_name }),
                MOUNT_TIMEOUT,
                None,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                let msg = util::clean_error(&e.message, 300);
                let kind = util::classify_error(&msg);
                self.mount_failed(name, &msg, kind, true);
                return;
            }
        };

        let polling = info
            .get("Features")
            .and_then(|f| f.get("ChangeNotify"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let vfs_opt = json!({
            "CacheMode": "full",
            "CacheMaxSize": format!("{cache_max_size_gb}G"),
            "CacheMaxAge": cache_max_age,
            "CacheMinFreeSpace": format!("{cache_min_free_gb}G"),
            "DirCacheTime": if polling { "168h" } else { "10m" },
            "PollInterval": "30s",
            "FastFingerprint": true,
            "ReadAhead": "16M",
            "WriteBack": "5s",
        });
        let mount_opt = json!({
            "AttrTimeout": "5s",
            "VolumeName": label,
            "AsyncRead": true,
        });
        let mut mount_params = json!({
            "fs": fs_name,
            "mountPoint": mp,
            "vfsOpt": vfs_opt,
            "mountOpt": mount_opt,
        });
        if !filter_rules.is_empty() {
            mount_params["_filter"] = json!({ "FilterRule": filter_rules });
        }

        if let Err(e) = self
            .rc("mount/mount", mount_params, MOUNT_TIMEOUT, None)
            .await
        {
            let msg = util::clean_error(&e.message, 300);
            let kind = util::classify_error(&msg);
            self.mount_failed(name, &msg, kind, true);
            return;
        }

        {
            let mut st = self.state.lock().unwrap();
            if let Some(d) = st.drives.get_mut(name) {
                d.mount_state = "mounted".to_string();
                d.mount_point = mp.clone();
                d.kernel_path = kpath;
                d.mounted_fs = fs_name;
                d.backoff = 0.0;
                d.retry_at = 0.0;
                d.error.clear();
                d.error_kind.clear();
            }
        }
        log_info!("mounted {name} at {mp}");
        self.mark();
        self.recent_changed(&format!("drive:{name}"), 3.0);

        let d_arc = Arc::clone(self);
        let name_owned = name.to_string();
        tokio::spawn(async move {
            d_arc.warm_drive(&name_owned).await;
        });
    }

    fn mount_failed(&self, name: &str, raw_msg: &str, kind: &str, mut retry: bool) {
        log_warn!("mount {name} failed ({kind}): {raw_msg}");
        let mut st = self.state.lock().unwrap();
        let note = if kind == "rate" {
            Self::shared_client_note_of(&st, name)
        } else {
            String::new()
        };
        let msg = if kind == "auth" {
            retry = false;
            format!("Sign-in expired or was revoked. Reconnect this account. ({raw_msg})")
        } else if kind == "rate" {
            if !note.is_empty() {
                format!("{note} Retrying meanwhile.")
            } else {
                format!("Rate-limited by the provider; retrying. ({raw_msg})")
            }
        } else {
            raw_msg.to_string()
        };

        if let Some(d) = st.drives.get_mut(name) {
            d.error = msg;
            d.error_kind = kind.to_string();
            d.mount_state = if kind == "network" || kind == "rate" {
                "waiting".to_string()
            } else {
                "error".to_string()
            };
            if retry {
                d.backoff = (d.backoff * 2.0).max(15.0).min(300.0);
                d.retry_at = util::now_unix() + d.backoff;
            } else {
                d.retry_at = f64::INFINITY;
            }
        }
        drop(st);
        self.mark();
    }

    pub async fn unmount_drive(&self, name: &str, force: bool) -> Result<(), UserError> {
        let (mounted_fs, mp) = {
            let st = self.state.lock().unwrap();
            let Some(d) = st.drives.get(name) else {
                return Ok(());
            };
            (d.mounted_fs.clone(), d.mount_point.clone())
        };

        if !force {
            let pending = match self
                .rc("vfs/stats", json!({ "fs": mounted_fs }), 5.0, None)
                .await
            {
                Ok(v) => {
                    let dc = v.get("diskCache");
                    let inp = dc
                        .and_then(|x| x.get("uploadsInProgress"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let q = dc
                        .and_then(|x| x.get("uploadsQueued"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    inp + q
                }
                Err(_) => 0,
            };
            if pending > 0 {
                return Err(UserError::with_code(
                    format!(
                        "{pending} file(s) are still uploading from {name}. Wait, or unmount anyway."
                    ),
                    "uploads_pending",
                ));
            }
        }

        {
            let mut st = self.state.lock().unwrap();
            if let Some(d) = st.drives.get_mut(name) {
                d.mount_state = "unmounting".to_string();
            }
        }
        self.mark();

        if let Err(e) = self
            .rc("mount/unmount", json!({ "mountPoint": mp }), 30.0, None)
            .await
        {
            let msg = util::clean_error(&e.message, 300);
            if !force {
                {
                    let mut st = self.state.lock().unwrap();
                    if let Some(d) = st.drives.get_mut(name) {
                        d.mount_state = "mounted".to_string();
                    }
                }
                self.mark();
                if msg.to_lowercase().contains("busy") {
                    return Err(UserError::with_code(
                        format!(
                            "{name} is in use (an open file or terminal). Close it, or unmount anyway."
                        ),
                        "busy",
                    ));
                }
                return Err(UserError::new(format!("Could not unmount {name}: {msg}")));
            }
            self.lazy_unmount(&mp).await;
            let _ = self
                .rc("mount/unmount", json!({ "mountPoint": mp }), 10.0, None)
                .await;
        }

        {
            let mut st = self.state.lock().unwrap();
            if let Some(d) = st.drives.get_mut(name) {
                d.mount_state = "off".to_string();
                d.error.clear();
                d.error_kind.clear();
                d.uploads = 0;
                d.cache_bytes = 0;
                d.cache_files = 0;
            }
        }
        log_info!("unmounted {name}");
        self.mark();

        let mp_rm = mp.clone();
        let _ = self.fs(move || fsops::remove_empty_dir(&mp_rm), 5.0).await;
        Ok(())
    }

    pub async fn lazy_unmount(&self, mp: &str) {
        let Some(fusermount) = util::which("fusermount3").or_else(|| util::which("fusermount"))
        else {
            return;
        };
        let mut cmd = Command::new(fusermount);
        cmd.args(["-u", "-z", mp])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        }
    }

    async fn warm_drive(&self, name: &str) {
        let (mounted_fs, mp) = {
            let st = self.state.lock().unwrap();
            let Some(d) = st.drives.get(name) else {
                return;
            };
            (d.mounted_fs.clone(), d.mount_point.clone())
        };

        let Ok(st_val) = self
            .rc("vfs/stats", json!({ "fs": mounted_fs }), 10.0, None)
            .await
        else {
            return;
        };
        if let Some(dc) = st_val.get("diskCache") {
            let meta = dc
                .get("pathMeta")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let data = dc
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut st = self.state.lock().unwrap();
            if let Some(d) = st.drives.get_mut(name) {
                d.meta_path = meta;
                d.data_path = data;
            }
        }
        if let Err(e) = self
            .rc("vfs/refresh", json!({ "fs": mounted_fs }), 120.0, None)
            .await
        {
            log_debug!("warm-up of {name} stopped: {e}");
            return;
        }
        let mp_c = mp.clone();
        let Ok(Ok(names)) = self.fs(move || fsops::top_dirs(&mp_c, 60), 20.0).await else {
            return;
        };
        let still_mounted = {
            let st = self.state.lock().unwrap();
            st.drives
                .get(name)
                .is_some_and(|d| d.mount_state == "mounted")
        };
        if !names.is_empty() && still_mounted {
            let mut params = Map::new();
            params.insert("fs".into(), Value::String(mounted_fs));
            for (i, n) in names.into_iter().enumerate() {
                params.insert(format!("dir{i}"), Value::String(n));
            }
            if let Err(e) = self
                .rc("vfs/refresh", Value::Object(params), 300.0, None)
                .await
            {
                log_debug!("warm-up of {name} stopped: {e}");
            }
        }
    }
}
