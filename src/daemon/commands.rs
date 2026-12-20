//! Client socket protocol (with SO_PEERCRED UID authentication) and general + streaming commands.

use crate::daemon::fsops;
use crate::daemon::types::{CLIENT_LINE_LIMIT, RECENT_FRESH, SYSTEM_DIRS, UserError};
use crate::daemon::{Daemon, DaemonState};
use crate::{config, log_error, paths, util};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;

impl Daemon {
    pub async fn handle_client(self: Arc<Self>, stream: UnixStream) {
        // Authenticate peer UID using Linux SO_PEERCRED before exchanging any bytes
        let peer_uid = match stream.peer_cred() {
            Ok(cred) => cred.uid(),
            Err(_) => return,
        };
        let my_uid = unsafe { libc::getuid() };
        if peer_uid != my_uid {
            return;
        }

        let (reader_half, mut writer_half) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<String>(64);

        let client_id = {
            let mut st = self.state.lock().unwrap();
            let id = st.next_client_id;
            st.next_client_id += 1;
            st.clients.insert(id, tx.clone());
            id
        };

        let _ = tx.try_send(self.state_line());

        let write_task = tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if writer_half.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });

        let mut reader = BufReader::new(reader_half);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => break,
                Ok(_) => {
                    if buf.len() > CLIENT_LINE_LIMIT {
                        break;
                    }
                    let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
                        continue;
                    };
                    if msg.is_object() {
                        let d = Arc::clone(&self);
                        let tx_c = tx.clone();
                        tokio::spawn(async move {
                            d.dispatch(tx_c, msg).await;
                        });
                    }
                }
                Err(_) => break,
            }
        }

        self.state.lock().unwrap().clients.remove(&client_id);
        drop(tx);
        write_task.abort();
    }

    async fn dispatch(self: Arc<Self>, tx: mpsc::Sender<String>, msg: Value) {
        let mid = msg.get("id").cloned().unwrap_or(Value::Null);
        let cmd = msg
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('-', "_");
        let args = msg
            .get("args")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));

        let result: Result<Value, UserError> = match cmd.as_str() {
            "ping" => Ok(json!({ "pong": true, "version": paths::VERSION })),
            "state" => {
                let st = self.state.lock().unwrap();
                Ok(json!({ "state": Self::build_state_locked(&st) }))
            }
            "touch" => self.cmd_touch().await,
            "shutdown" => self.cmd_shutdown().await,
            "restart_engine" => self.cmd_restart_engine().await,
            "log" => self.cmd_log(&args).await,
            "set_setting" => self.cmd_set_setting(&args).await,
            "stream" => self.cmd_stream(&args).await,
            "stream_all" => self.cmd_stream_all(&args).await,
            "retry" => self.cmd_retry(&args).await,
            "unmount_anyway" => self.cmd_unmount_anyway(&args).await,
            "takeover" => self.cmd_takeover(&args).await,
            "set_drive" => self.cmd_set_drive(&args).await,
            "set_drive_folders" => self.cmd_set_drive_folders(&args).await,
            "browse" => self.cmd_browse(&args).await,
            "folder_size" => self.cmd_folder_size(&args).await,
            "add_folder" => self.cmd_add_folder(&args).await,
            "remove_folder" => self.cmd_remove_folder(&args).await,
            "pause_folder" => self.cmd_pause_folder(&args).await,
            "set_folder" => self.cmd_set_folder(&args).await,
            "set_excludes" => self.cmd_set_excludes(&args).await,
            "sync_now" => self.cmd_sync_now(&args).await,
            "resolve" => self.cmd_resolve(&args).await,
            "clear_conflicts" => self.cmd_clear_conflicts(&args).await,
            "client_guide" => self.cmd_client_guide(&args).await,
            "dismiss_hint" => self.cmd_dismiss_hint(&args).await,
            "cancel_auth" => self.cmd_cancel_auth().await,
            "dismiss_auth" => self.cmd_dismiss_auth().await,
            "add_oauth" => self.cmd_add_oauth(&args).await,
            "add_credentials" => self.cmd_add_credentials(&args).await,
            "continue_auth" => self.cmd_continue_auth(&args).await,
            "set_client_id" => self.cmd_set_client_id(&args).await,
            "reconnect" => self.cmd_reconnect(&args).await,
            "remove_remote" => self.cmd_remove_remote(&args).await,
            other => Err(UserError::new(format!("Unknown command: {other}"))),
        };

        let reply = match result {
            Ok(data) => {
                let message = data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                json!({
                    "type": "reply",
                    "id": mid,
                    "ok": true,
                    "data": data,
                    "message": message,
                })
            }
            Err(e) => {
                let mut obj = json!({
                    "type": "reply",
                    "id": mid,
                    "ok": false,
                    "error": e.message,
                });
                if !e.code.is_empty()
                    && let Some(m) = obj.as_object_mut()
                {
                    m.insert("code".into(), Value::String(e.code));
                }
                obj
            }
        };

        match serde_json::to_string(&reply) {
            Ok(line) => {
                let _ = tx.send(line).await;
            }
            Err(e) => log_error!("failed to serialize reply for {cmd}: {e}"),
        }
        self.mark();
    }

    pub fn need_engine_locked(st: &DaemonState) -> Result<(), UserError> {
        if st.engine_state != "running" {
            return Err(UserError::new(if st.engine_error.is_empty() {
                "rclone is starting, try again in a moment".to_string()
            } else {
                st.engine_error.clone()
            }));
        }
        Ok(())
    }

    pub fn need_online_locked(st: &DaemonState) -> Result<(), UserError> {
        if st.cfg.work_offline {
            return Err(UserError::new(
                "Working offline; nothing connects until you go back online",
            ));
        }
        Ok(())
    }

    pub fn drive_name_from_args(st: &DaemonState, args: &Value) -> Result<String, UserError> {
        let name = args
            .get("remote")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !st.remotes.contains_key(&name) || !st.drives.contains_key(&name) {
            return Err(UserError::new(format!("No drive named '{name}'")));
        }
        Ok(name)
    }

    pub fn folder_id_from_args(st: &DaemonState, args: &Value) -> Result<String, UserError> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !st.folders.contains_key(&id) {
            return Err(UserError::new("That folder is no longer kept local"));
        }
        Ok(id)
    }

    async fn cmd_touch(&self) -> Result<Value, UserError> {
        let now = util::now_unix();
        {
            let mut st = self.state.lock().unwrap();
            st.looked_at = util::monotonic_secs();
            if now - st.recent_at > RECENT_FRESH {
                st.recent_at = 0.0;
            }
            st.backups_stale = true;
            let remote_names: Vec<String> = st.remotes.keys().cloned().collect();
            for name in remote_names {
                if let Some(q) = st.st.quota.get_mut(&name)
                    && now - q.at > 10.0 * 60.0
                    && !q.unsupported
                {
                    q.at = 0.0;
                }
            }
        }
        self.tick_now.notify_one();
        Ok(json!({}))
    }

    async fn cmd_shutdown(self: &Arc<Self>) -> Result<Value, UserError> {
        let d = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            d.request_stop();
        });
        Ok(json!({ "message": "Stopping" }))
    }

    async fn cmd_restart_engine(&self) -> Result<Value, UserError> {
        self.terminate_engine().await;
        Ok(json!({ "message": "Restarting rclone" }))
    }

    async fn cmd_log(&self, args: &Value) -> Result<Value, UserError> {
        let lines = args
            .get("lines")
            .and_then(Value::as_u64)
            .unwrap_or(80)
            .clamp(10, 500) as usize;
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("rclone");
        if source != "rclone" && source != "daemon" {
            return Err(UserError::new("The log source is rclone or daemon"));
        }
        let path = if source == "rclone" {
            paths::rclone_log()
        } else {
            paths::daemon_log()
        };
        let path_c = path.clone();
        let tail = self
            .fs(move || util::tail_lines(&path_c, lines, 256 * 1024), 10.0)
            .await
            .unwrap_or_default();
        Ok(json!({ "lines": tail, "path": path.to_string_lossy() }))
    }

    async fn cmd_set_setting(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let key = args.get("key").and_then(Value::as_str).unwrap_or("");
        if !config::is_settable(key) {
            return Err(UserError::new(format!("Unknown setting '{key}'")));
        }
        let raw_val = args.get("value").cloned().unwrap_or(Value::Null);
        let value = config::coerce(key, &raw_val).map_err(UserError::new)?;

        let (was_offline, old_points, drive_names) = {
            let mut st = self.state.lock().unwrap();
            if key == "cloud_root" {
                let root = paths::expand(value.as_str().unwrap_or(""));
                let home = paths::expand("~");
                if root == Path::new("/")
                    || root == home
                    || SYSTEM_DIRS
                        .iter()
                        .any(|s| paths::is_within(&root, Path::new(s)))
                {
                    return Err(UserError::new("Pick a dedicated folder for that"));
                }
            }

            let was_offline = st.cfg.work_offline;
            let old_points: Vec<(String, String)> = st
                .drives
                .iter()
                .filter(|(_, d)| d.mount_state != "mounted")
                .map(|(n, _)| {
                    (
                        n.clone(),
                        Self::desired_mount_point_of(&st, n)
                            .to_string_lossy()
                            .into_owned(),
                    )
                })
                .collect();

            st.cfg.set_setting(key, &value).map_err(UserError::new)?;
            Self::save_cfg_locked(&st);

            let names: Vec<String> = st.drives.keys().cloned().collect();
            (was_offline, old_points, names)
        };

        let mut message = "Saved".to_string();
        if key == "cloud_root" {
            for (name, old) in old_points {
                let new_pt = {
                    let st = self.state.lock().unwrap();
                    Self::desired_mount_point_of(&st, &name)
                        .to_string_lossy()
                        .into_owned()
                };
                if old != new_pt {
                    let _ = self.fs(move || fsops::remove_empty_dir(&old), 5.0).await;
                }
            }
            self.ensure_cloud_root().await;
            for name in drive_names {
                let d = Arc::clone(self);
                tokio::spawn(async move {
                    d.reconcile_drive(&name, true, false).await;
                });
            }
        } else if key == "sync_interval_min" {
            let mins = value.as_i64().unwrap_or(5) as f64;
            let mut st = self.state.lock().unwrap();
            for f in st.folders.values_mut() {
                if f.initialized {
                    f.next_due = f.next_due.min(f.last_sync + mins * 60.0);
                }
            }
        } else if key.starts_with("cache_") {
            message = "Saved; applies the next time each drive is mounted".to_string();
        } else if key == "work_offline" {
            message = self.work_offline_changed(was_offline);
        }

        self.mark();
        Ok(json!({ "message": message }))
    }

    pub async fn cmd_stream(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let on = args.get("on").and_then(Value::as_bool).unwrap_or(true);
        let name = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            if on {
                Self::need_online_locked(&st)?;
            }
            name
        };
        let mut change = json!({ "remote": name, "enabled": on });
        if on {
            change["mode"] = json!("stream");
        }
        self.cmd_set_drive(&change).await?;

        let (mstate, err, err_kind, mp) = {
            let st = self.state.lock().unwrap();
            let d = &st.drives[&name];
            (
                d.mount_state.clone(),
                d.error.clone(),
                d.error_kind.clone(),
                d.mount_point.clone(),
            )
        };
        if on && mstate != "mounted" {
            return Err(UserError::with_code(
                if err.is_empty() {
                    format!("Could not mount {name}")
                } else {
                    err
                },
                err_kind,
            ));
        }
        Ok(json!({
            "message": if on {
                format!("Streaming {name} at {mp}")
            } else {
                format!("{name} is not streaming")
            }
        }))
    }

    async fn cmd_stream_all(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let on = args.get("on").and_then(Value::as_bool).unwrap_or(true);
        let names = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            if on {
                Self::need_online_locked(&st)?;
            }
            st.remotes.keys().cloned().collect::<Vec<String>>()
        };

        let mut handles = Vec::new();
        for n in &names {
            let d = Arc::clone(self);
            let n_c = n.clone();
            handles.push(tokio::spawn(async move {
                let res = d
                    .cmd_set_drive(&json!({ "remote": n_c, "enabled": on }))
                    .await;
                (n_c, res)
            }));
        }

        let mut failed = Vec::new();
        for h in handles {
            if let Ok((n, Err(e))) = h.await {
                failed.push(format!("{n}: {e}"));
            }
        }
        if !failed.is_empty() {
            return Err(UserError::new(failed.join("; ")));
        }
        Ok(json!({
            "message": if on { "Connected all drives" } else { "Disconnected all drives" }
        }))
    }

    async fn cmd_retry(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let name = {
            let mut st = self.state.lock().unwrap();
            let name = Self::drive_name_from_args(&st, args)?;
            if let Some(d) = st.drives.get_mut(&name) {
                d.retry_at = 0.0;
                d.backoff = 0.0;
                if matches!(d.mount_state.as_str(), "error" | "waiting") {
                    d.mount_state = "off".to_string();
                }
            }
            name
        };
        self.reconcile_drive(&name, true, true).await;
        let st = self.state.lock().unwrap();
        let d = &st.drives[&name];
        let msg = if d.error.is_empty() {
            format!("{name}: {}", d.mount_state)
        } else {
            d.error.clone()
        };
        Ok(json!({ "message": msg }))
    }

    async fn cmd_unmount_anyway(&self, args: &Value) -> Result<Value, UserError> {
        let (name, lock) = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            if !st.cfg.work_offline {
                return Err(UserError::new(format!("{name} isn't on its way offline")));
            }
            (name.clone(), Arc::clone(&st.drives[&name].lock))
        };
        let _guard = lock.lock().await;
        let mounted = self
            .state
            .lock()
            .unwrap()
            .drives
            .get(&name)
            .is_some_and(|d| d.mount_state == "mounted");
        if mounted {
            self.unmount_drive(&name, true).await?;
        }
        Ok(json!({ "message": format!("Disconnected {name}") }))
    }

    async fn cmd_takeover(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let (name, desired) = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            Self::need_online_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            let desired = Self::desired_mount_point_of(&st, &name)
                .to_string_lossy()
                .into_owned();
            (name, desired)
        };
        let mp = self
            .fs(move || fsops::kernel_path(&desired), 5.0)
            .await
            .map_err(UserError::new)?;

        if let Some(fusermount) = util::which("fusermount3").or_else(|| util::which("fusermount")) {
            let mut cmd = Command::new(fusermount);
            cmd.args(["-u", &mp])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            let ok = if let Ok(child) = cmd.spawn() {
                tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .is_some_and(|o| o.status.success())
            } else {
                false
            };
            if !ok {
                self.lazy_unmount(&mp).await;
            }
        }

        {
            let mut st = self.state.lock().unwrap();
            if let Some(d) = st.drives.get_mut(&name) {
                d.mount_state = "off".to_string();
                d.retry_at = 0.0;
            }
            let rc = Self::remote_cfg_mut(&mut st, &name);
            rc.mode = Some("stream".to_string());
            rc.enabled = Some(true);
            rc.stream = None;
            rc.folders.clear();
            Self::save_cfg_locked(&st);
        }
        self.rebuild_folders();

        self.reconcile_drive(&name, true, true).await;
        let (mstate, err) = {
            let st = self.state.lock().unwrap();
            let d = &st.drives[&name];
            (d.mount_state.clone(), d.error.clone())
        };
        if mstate != "mounted" {
            return Err(UserError::new(if err.is_empty() {
                "Could not take over the mount".to_string()
            } else {
                err
            }));
        }
        Ok(json!({ "message": format!("{name} is now streamed by {}", paths::APP_NAME) }))
    }

    pub fn desired_sync_folder_specs(st: &DaemonState, name: &str) -> Vec<config::FolderSpec> {
        let Some(rc) = st.cfg.remotes.get(name) else {
            return Vec::new();
        };
        let cloud_root = Self::cloud_root_of(st);
        let default_local = |p: &str| -> String {
            if p.is_empty() {
                cloud_root.join(name).to_string_lossy().into_owned()
            } else {
                cloud_root.join(name).join(p).to_string_lossy().into_owned()
            }
        };
        let existing: HashMap<String, config::FolderSpec> = rc
            .folders
            .iter()
            .map(|f| (f.path.clone(), f.clone()))
            .collect();
        let selected = if rc.folder_mode() == "include" && !rc.folder_selection.is_empty() {
            rc.folder_selection.clone()
        } else {
            vec![String::new()]
        };
        let mut out = Vec::new();
        for path in selected {
            if let Some(mut f) = existing.get(&path).cloned() {
                if f.local.is_empty() {
                    f.local = default_local(&path);
                }
                out.push(f);
            } else {
                out.push(config::FolderSpec {
                    id: config::new_id(),
                    path: path.clone(),
                    local: default_local(&path),
                    paused: false,
                    label: None,
                    excludes: None,
                });
            }
        }
        out
    }

    pub async fn cmd_set_drive_folders(
        self: &Arc<Self>,
        args: &Value,
    ) -> Result<Value, UserError> {
        let remote = args
            .get("remote")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mode_raw = args
            .get("folder_mode")
            .and_then(Value::as_str)
            .unwrap_or("all")
            .trim();
        let mode = match mode_raw {
            "include" => "include",
            "exclude" => "exclude",
            _ => "all",
        };
        let raw_sel: Vec<String> = args
            .get("folder_selection")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let selection = if mode == "all" {
            Vec::new()
        } else {
            config::normalize_folder_selection(&raw_sel)
        };

        struct Change {
            name: String,
            was_sync: bool,
            was_enabled: bool,
            removed_ids: Vec<String>,
            need_rebuild: bool,
            unmount_first: bool,
            lock: Arc<tokio::sync::Mutex<()>>,
        }

        let change = {
            let mut st = self.state.lock().unwrap();
            let name = Self::drive_name_from_args(&st, &json!({ "remote": remote }))?;
            let (is_sync, is_enabled, was_mounted) = {
                let rc = st.cfg.remotes.get(&name);
                let is_sync = rc.is_some_and(|r| r.is_sync());
                let is_enabled = rc.is_some_and(|r| r.is_enabled());
                let mounted = st
                    .drives
                    .get(&name)
                    .is_some_and(|d| d.mount_state == "mounted");
                (is_sync, is_enabled, mounted)
            };
            let old_ids: HashSet<String> = st
                .cfg
                .remotes
                .get(&name)
                .map(|r| r.folders.iter().map(|f| f.id.clone()).collect())
                .unwrap_or_default();
            {
                let rc = Self::remote_cfg_mut(&mut st, &name);
                rc.folder_mode = Some(mode.to_string());
                rc.folder_selection = selection.clone();
            }
            let mut need_rebuild = false;
            let mut removed_ids = Vec::new();
            let mut unmount_first = false;
            if is_sync {
                let new_specs = Self::desired_sync_folder_specs(&st, &name);
                let new_ids: HashSet<String> = new_specs.iter().map(|f| f.id.clone()).collect();
                removed_ids = old_ids
                    .into_iter()
                    .filter(|id| !new_ids.contains(id))
                    .collect();
                if let Some(rc) = st.cfg.remotes.get_mut(&name) {
                    rc.folders = new_specs;
                }
                need_rebuild = true;
            } else if was_mounted && is_enabled {
                unmount_first = true;
            }
            Self::save_cfg_locked(&st);
            let lock = st
                .drives
                .get(&name)
                .map(|d| Arc::clone(&d.lock))
                .ok_or_else(|| UserError::new(format!("No drive named '{name}'")))?;
            Change {
                name,
                was_sync: is_sync,
                was_enabled: is_enabled,
                removed_ids,
                need_rebuild,
                unmount_first,
                lock,
            }
        };

        for id in &change.removed_ids {
            self.cancel_sync(id, 30.0).await;
        }
        if change.unmount_first {
            let _guard = change.lock.lock().await;
            let _ = self.unmount_drive(&change.name, false).await;
        }
        if change.need_rebuild {
            self.rebuild_folders();
        }
        if change.was_sync {
            if change.was_enabled {
                let fids: Vec<String> = self
                    .state
                    .lock()
                    .unwrap()
                    .folders
                    .values()
                    .filter(|f| f.remote == change.name)
                    .map(|f| f.id.clone())
                    .collect();
                for fid in fids {
                    self.ensure_watching(&fid);
                }
                self.wake_scheduler();
            }
        } else if change.unmount_first {
            self.reconcile_drive(&change.name, true, false).await;
        }
        self.mark();
        Ok(json!({ "message": "Saved" }))
    }

    async fn cmd_set_drive(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        struct DriveChange {
            name: String,
            new_mode: String,
            new_enabled: bool,
            folder_ids_to_cancel: Vec<String>,
            need_rebuild: bool,
            unmount_needed: bool,
            original_mounted: bool,
        }

        let change = {
            let mut st = self.state.lock().unwrap();
            let name = Self::drive_name_from_args(&st, args)?;

            let (old_mode, old_enabled) = st
                .cfg
                .remotes
                .get(&name)
                .map(|r| (r.mode().to_string(), r.is_enabled()))
                .unwrap_or_else(|| ("stream".to_string(), false));

            let mut requested_mode = old_mode.clone();
            if let Some(mv) = args.get("mode") {
                let m = mv.as_str().unwrap_or("").trim();
                if m != "stream" && m != "sync" {
                    return Err(UserError::new("Mode must be 'stream' or 'sync'"));
                }
                requested_mode = m.to_string();
            }
            let requested_enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(old_enabled);

            let original_mounted = st
                .drives
                .get(&name)
                .is_some_and(|d| d.mount_state == "mounted");
            let mut need_rebuild = false;

            if let Some(mp_val) = args.get("mount_path") {
                let raw = mp_val.as_str().unwrap_or("").trim().to_string();
                if !raw.is_empty() {
                    let mp = paths::expand(&raw);
                    let home = paths::expand("~");
                    if mp == Path::new("/")
                        || mp == home
                        || SYSTEM_DIRS
                            .iter()
                            .any(|s| paths::is_within(&mp, Path::new(s)))
                    {
                        return Err(UserError::new(
                            "Pick a dedicated empty folder to mount into",
                        ));
                    }
                    for f in st.folders.values() {
                        if f.remote == name && f.path.is_empty() {
                            continue;
                        }
                        if paths::overlaps(Path::new(&f.local), &mp) {
                            return Err(UserError::new(format!(
                                "{} (kept local) can't overlap a mount folder",
                                f.local
                            )));
                        }
                    }
                    for other in st.drives.keys() {
                        if other != &name
                            && paths::overlaps(&Self::desired_mount_point_of(&st, other), &mp)
                        {
                            return Err(UserError::new(format!(
                                "That overlaps where {other} is mounted"
                            )));
                        }
                    }
                    let default_mp = Self::cloud_root_of(&st).join(&name);
                    let rc = Self::remote_cfg_mut(&mut st, &name);
                    rc.mount_path = if mp == default_mp { None } else { Some(raw) };
                } else {
                    Self::remote_cfg_mut(&mut st, &name).mount_path = None;
                }
                // Keep a root sync folder's local path in step with the drive path
                let desired = Self::desired_mount_point_of(&st, &name)
                    .to_string_lossy()
                    .into_owned();
                if let Some(rc) = st.cfg.remotes.get_mut(&name) {
                    for f in &mut rc.folders {
                        if f.path.is_empty() {
                            f.local = desired.clone();
                        }
                    }
                }
                // Root sync folder may have moved: rebuild state/watchers below
                if st
                    .cfg
                    .remotes
                    .get(&name)
                    .is_some_and(|rc| rc.is_sync() && !rc.folders.is_empty())
                {
                    need_rebuild = true;
                }
            }

            if let Some(lbl_val) = args.get("label") {
                let lbl = lbl_val.as_str().unwrap_or("").trim().to_string();
                let rc = Self::remote_cfg_mut(&mut st, &name);
                rc.label = if !lbl.is_empty() && lbl != name {
                    Some(lbl)
                } else {
                    None
                };
            }

            let mode_changed = requested_mode != old_mode;
            let mut folder_ids_to_cancel = Vec::new();
            let mut unmount_needed = false;

            if mode_changed {
                if requested_mode == "sync" {
                    if original_mounted {
                        unmount_needed = true;
                    }
                    let old_ids: Vec<String> = st
                        .cfg
                        .remotes
                        .get(&name)
                        .map(|r| r.folders.iter().map(|f| f.id.clone()).collect())
                        .unwrap_or_default();
                    let new_specs = Self::desired_sync_folder_specs(&st, &name);
                    let new_ids: HashSet<String> =
                        new_specs.iter().map(|f| f.id.clone()).collect();
                    folder_ids_to_cancel = old_ids
                        .into_iter()
                        .filter(|id| !new_ids.contains(id))
                        .collect();
                    if let Some(rc) = st.cfg.remotes.get_mut(&name) {
                        rc.folders = new_specs;
                    }
                    need_rebuild = true;
                } else {
                    let fids: Vec<String> = st
                        .cfg
                        .remotes
                        .get(&name)
                        .map(|r| r.folders.iter().map(|f| f.id.clone()).collect())
                        .unwrap_or_default();
                    if !fids.is_empty() {
                        folder_ids_to_cancel = fids;
                        if let Some(rc) = st.cfg.remotes.get_mut(&name) {
                            rc.folders.clear();
                        }
                        need_rebuild = true;
                    }
                }
            }

            if !requested_enabled && old_enabled {
                if requested_mode == "stream" && original_mounted {
                    unmount_needed = true;
                }
                if requested_mode == "sync" {
                    let fids: Vec<String> = st
                        .cfg
                        .remotes
                        .get(&name)
                        .map(|r| r.folders.iter().map(|f| f.id.clone()).collect())
                        .unwrap_or_default();
                    for f in fids {
                        if !folder_ids_to_cancel.contains(&f) {
                            folder_ids_to_cancel.push(f);
                        }
                    }
                }
            }

            {
                let rc = Self::remote_cfg_mut(&mut st, &name);
                rc.mode = Some(requested_mode.clone());
                rc.enabled = Some(requested_enabled);
                rc.stream = None;
            }
            if requested_enabled && requested_mode == "stream"
                && let Some(d) = st.drives.get_mut(&name)
            {
                d.retry_at = 0.0;
                d.backoff = 0.0;
            }
            Self::save_cfg_locked(&st);

            DriveChange {
                name,
                new_mode: requested_mode,
                new_enabled: requested_enabled,
                folder_ids_to_cancel,
                need_rebuild,
                unmount_needed,
                original_mounted,
            }
        };

        for fid in &change.folder_ids_to_cancel {
            self.cancel_sync(fid, 30.0).await;
        }
        if change.unmount_needed || (change.original_mounted && !change.new_enabled) {
            let lock = self
                .state
                .lock()
                .unwrap()
                .drives
                .get(&change.name)
                .map(|d| Arc::clone(&d.lock));
            if let Some(lock) = lock {
                let _guard = lock.lock().await;
                let _ = self.unmount_drive(&change.name, false).await;
            }
        }
        if change.need_rebuild {
            self.rebuild_folders();
        }

        if change.new_mode == "stream" && change.new_enabled {
            self.reconcile_drive(&change.name, true, false).await;
        } else if change.new_mode == "sync" && change.new_enabled {
            let fids: Vec<String> = self
                .state
                .lock()
                .unwrap()
                .folders
                .values()
                .filter(|f| f.remote == change.name)
                .map(|f| f.id.clone())
                .collect();
            for fid in fids {
                self.ensure_watching(&fid);
            }
            self.wake_scheduler();
        }

        self.mark();
        Ok(json!({ "message": "Saved" }))
    }
}
