//! Client socket protocol (with SO_PEERCRED UID authentication) and general + streaming commands.

use crate::daemon::fsops;
use crate::daemon::types::{CLIENT_LINE_LIMIT, RECENT_FRESH, SYSTEM_DIRS, UserError};
use crate::daemon::{Daemon, DaemonState};
use crate::{config, log_error, paths, util};
use serde_json::{Value, json};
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

        let (was_offline, old_local, old_points, drive_names) = {
            let mut st = self.state.lock().unwrap();
            if key == "mount_root" || key == "local_root" {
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
                let other = if key == "mount_root" {
                    Self::local_root_of(&st)
                } else {
                    Self::mount_root_of(&st)
                };
                if paths::overlaps(&root, &other) {
                    return Err(UserError::new(
                        "The stream and sync folders must be separate (neither inside the other)",
                    ));
                }
                if key == "mount_root" {
                    for f in st.folders.values() {
                        if paths::overlaps(Path::new(&f.local), &root) {
                            return Err(UserError::new(format!(
                                "{} (kept local) can't be inside the streaming folder",
                                f.local
                            )));
                        }
                    }
                }
            }

            let was_offline = st.cfg.work_offline;
            let old_local = Self::local_root_of(&st).to_string_lossy().into_owned();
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
            (was_offline, old_local, old_points, names)
        };

        let mut message = "Saved".to_string();
        if key == "mount_root" {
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
            for name in drive_names {
                let d = Arc::clone(self);
                tokio::spawn(async move {
                    d.reconcile_drive(&name, true, false).await;
                });
            }
        } else if key == "local_root" {
            let new_local = {
                let st = self.state.lock().unwrap();
                Self::local_root_of(&st).to_string_lossy().into_owned()
            };
            if old_local != new_local {
                let _ = self
                    .fs(move || fsops::remove_empty_dir(&old_local), 5.0)
                    .await;
            }
            self.ensure_local_root().await;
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
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let (name, mounted_now, lock) = {
            let mut st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            if on {
                Self::need_online_locked(&st)?;
            }
            Self::remote_cfg_mut(&mut st, &name).stream = on;
            Self::save_cfg_locked(&st);
            let d = st.drives.get_mut(&name).unwrap();
            let mounted_now = d.mount_state == "mounted";
            if on {
                d.retry_at = 0.0;
                d.backoff = 0.0;
            }
            (name, mounted_now, Arc::clone(&d.lock))
        };

        if !on && mounted_now {
            let _guard = lock.lock().await;
            if let Err(e) = self.unmount_drive(&name, force).await {
                let mut st = self.state.lock().unwrap();
                Self::remote_cfg_mut(&mut st, &name).stream = true;
                Self::save_cfg_locked(&st);
                return Err(e);
            }
            return Ok(json!({ "message": format!("Stopped streaming {name}") }));
        }

        self.reconcile_drive(&name, true, true).await;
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
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let names = {
            let mut st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            if on {
                Self::need_online_locked(&st)?;
            }
            let names: Vec<String> = st.remotes.keys().cloned().collect();
            for n in &names {
                Self::remote_cfg_mut(&mut st, n).stream = on;
                if on && let Some(d) = st.drives.get_mut(n) {
                    d.retry_at = 0.0;
                }
            }
            Self::save_cfg_locked(&st);
            names
        };

        let mut handles = Vec::new();
        for n in &names {
            let d = Arc::clone(self);
            let n_c = n.clone();
            handles.push(tokio::spawn(async move {
                let res = d
                    .cmd_stream(&json!({ "remote": n_c, "on": on, "force": force }))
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
            "message": if on { "Streaming all drives" } else { "Stopped streaming all drives" }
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
            Self::remote_cfg_mut(&mut st, &name).stream = true;
            Self::save_cfg_locked(&st);
        }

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

    async fn cmd_set_drive(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let (name, need_remount, lock) = {
            let mut st = self.state.lock().unwrap();
            let name = Self::drive_name_from_args(&st, args)?;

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
                    let default_mp = Self::mount_root_of(&st).join(&name);
                    let rc = Self::remote_cfg_mut(&mut st, &name);
                    rc.mount_path = if mp == default_mp { None } else { Some(raw) };
                } else {
                    Self::remote_cfg_mut(&mut st, &name).mount_path = None;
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

            Self::save_cfg_locked(&st);
            let desired = Self::desired_mount_point_of(&st, &name)
                .to_string_lossy()
                .into_owned();
            let d = &st.drives[&name];
            let remount = d.mount_state == "mounted" && d.mount_point != desired;
            (name, remount, Arc::clone(&d.lock))
        };

        if need_remount {
            {
                let _guard = lock.lock().await;
                self.unmount_drive(&name, false).await?;
            }
            self.reconcile_drive(&name, true, false).await;
        }
        self.mark();
        Ok(json!({ "message": "Saved" }))
    }
}
