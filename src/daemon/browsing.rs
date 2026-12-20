//! Commands for browsing clouds, keeping folders local, pause/resume, offline mode, and filters.

use crate::daemon::fsops;
use crate::daemon::types::{
    DEBOUNCE, MAX_BROWSE_ENTRIES, SYSTEM_DIRS, UserError, clean_remote_path,
};
use crate::daemon::{Daemon, DaemonState};
use crate::{config, filters, log_info, paths, providers, util};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

impl Daemon {
    pub async fn cmd_browse(&self, args: &Value) -> Result<Value, UserError> {
        let (name, mount_state, mount_point, cloud_root, kept) = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            let d = &st.drives[&name];
            let kept: HashMap<String, String> = st
                .folders
                .values()
                .filter(|f| f.remote == name)
                .map(|f| (f.path.clone(), f.id.clone()))
                .collect();
            (
                name,
                d.mount_state.clone(),
                d.mount_point.clone(),
                Self::cloud_root_of(&st),
                kept,
            )
        };

        let path = clean_remote_path(args.get("path").and_then(Value::as_str).unwrap_or(""))?;
        let mut dirs: Option<Vec<String>> = None;

        if mount_state == "mounted" {
            let full = Path::new(&mount_point)
                .join(&path)
                .to_string_lossy()
                .into_owned();
            if let Ok(Ok(found)) = self
                .fs(move || fsops::list_dirs(&full, MAX_BROWSE_ENTRIES), 20.0)
                .await
            {
                dirs = Some(found);
            }
        }

        let dirs = match dirs {
            Some(d) => d,
            None => {
                let res = self
                    .rc(
                        "operations/list",
                        json!({
                            "fs": format!("{name}:"),
                            "remote": path,
                            "opt": { "dirsOnly": true, "noModTime": true, "noMimeType": true },
                        }),
                        60.0,
                        None,
                    )
                    .await?;
                let mut found: Vec<String> = res
                    .get("list")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|i| i.get("IsDir").and_then(Value::as_bool) == Some(true))
                            .filter_map(|i| i.get("Name").and_then(Value::as_str))
                            .filter(|n| !n.starts_with('.'))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                found.sort_by_key(|a| a.to_lowercase());
                found.truncate(MAX_BROWSE_ENTRIES);
                found
            }
        };

        let mut entries = Vec::with_capacity(dirs.len());
        for n in &dirs {
            let p = if path.is_empty() {
                n.clone()
            } else {
                format!("{path}/{n}")
            };
            let inside = kept
                .keys()
                .any(|kp| kp.is_empty() || p == *kp || p.starts_with(&format!("{kp}/")));
            let contains = kept.keys().any(|kp| kp.starts_with(&format!("{p}/")));
            entries.push(json!({
                "name": util::neutralize_controls(n, false),
                "path": p,
                "kept": inside,
                "containsKept": contains,
            }));
        }

        let kept_here = kept
            .keys()
            .any(|kp| kp.is_empty() || path == *kp || path.starts_with(&format!("{kp}/")));
        let contains_kept = kept
            .keys()
            .any(|kp| kp.starts_with(&format!("{path}/")) || (path.is_empty() && !kp.is_empty()));
        let suggested = if path.is_empty() {
            cloud_root.join(&name)
        } else {
            cloud_root.join(&name).join(&path)
        };

        Ok(json!({
            "remote": name,
            "path": path,
            "dirs": entries,
            "keptHere": kept_here,
            "containsKept": contains_kept,
            "suggestedLocal": suggested.to_string_lossy(),
            "truncated": dirs.len() >= MAX_BROWSE_ENTRIES,
        }))
    }

    pub async fn cmd_folder_size(&self, args: &Value) -> Result<Value, UserError> {
        let (name, rtype) = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            let rtype = st.remotes[&name].rtype.clone();
            (name, rtype)
        };
        let path = clean_remote_path(args.get("path").and_then(Value::as_str).unwrap_or(""))?;
        let timeout = args.get("timeout").and_then(Value::as_f64).unwrap_or(60.0);
        let res = self
            .rc(
                "operations/size",
                json!({ "fs": providers::bisync_remote_spec(&name, &rtype, &path) }),
                timeout,
                None,
            )
            .await?;
        Ok(json!({
            "count": res.get("count").and_then(Value::as_i64).unwrap_or(0),
            "bytes": res.get("bytes").and_then(Value::as_i64).unwrap_or(0),
        }))
    }

    fn validate_local_locked(
        st: &DaemonState,
        local: &Path,
        remote: &str,
        rpath: &str,
        exclude: &str,
    ) -> Result<(), UserError> {
        let home = paths::expand("~");
        if local == Path::new("/")
            || local == home
            || SYSTEM_DIRS
                .iter()
                .any(|s| paths::is_within(local, Path::new(s)))
        {
            return Err(UserError::new(
                "Pick a dedicated folder for this, not your whole home or a system folder",
            ));
        }
        let cloud_root = Self::cloud_root_of(st);
        if local == cloud_root.as_path() {
            return Err(UserError::new(
                "Pick a dedicated folder for this, not the Cloud folder itself",
            ));
        }
        for name in st.drives.keys() {
            let stream_mode = st
                .cfg
                .remotes
                .get(name)
                .is_some_and(|rc| rc.is_stream());
            if stream_mode && paths::overlaps(local, &Self::desired_mount_point_of(st, name)) {
                return Err(UserError::new(format!(
                    "The local copy can't overlap where {name} is mounted"
                )));
            }
        }
        for p in [paths::state_dir(), paths::config_dir()] {
            if paths::overlaps(local, &p) {
                return Err(UserError::new(format!(
                    "The local copy can't be inside {}'s own folders",
                    paths::APP_NAME
                )));
            }
        }
        for f in st.folders.values() {
            if f.id == exclude {
                continue;
            }
            if paths::overlaps(local, Path::new(&f.local)) {
                return Err(UserError::new(format!(
                    "That overlaps {}, which is already kept local",
                    f.local
                )));
            }
            if f.remote == remote
                && (f.path.is_empty()
                    || rpath.is_empty()
                    || rpath == f.path
                    || rpath.starts_with(&format!("{}/", f.path))
                    || f.path.starts_with(&format!("{rpath}/")))
            {
                let shown = if f.path.is_empty() { "/" } else { &f.path };
                return Err(UserError::new(format!(
                    "That overlaps '{shown}' on {remote}, which is already kept local"
                )));
            }
        }
        Ok(())
    }

    pub async fn cmd_add_folder(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let rpath = clean_remote_path(args.get("path").and_then(Value::as_str).unwrap_or(""))?;
        let raw_local = args
            .get("local")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let size = args.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);

        // Adding a synced folder requires the drive to be in Sync mode; if it was streaming,
        // unmount it first so the local folder isn't created inside the FUSE mount.
        let (name, was_stream_mounted, lock) = {
            let st = self.state.lock().unwrap();
            let name = Self::drive_name_from_args(&st, args)?;
            if !st.remotes.contains_key(&name) {
                return Err(UserError::new(format!("No drive named '{name}'")));
            }
            let d = &st.drives[&name];
            let was_stream = st
                .cfg
                .remotes
                .get(&name)
                .is_some_and(|rc| rc.is_stream());
            let mounted_now = was_stream && d.mount_state == "mounted";
            (name, mounted_now, Arc::clone(&d.lock))
        };
        if was_stream_mounted {
            let _guard = lock.lock().await;
            self.unmount_drive(&name, false).await?;
        }

        let (local, fid, work_offline) = {
            let mut st = self.state.lock().unwrap();
            let local = if !raw_local.is_empty() {
                paths::expand(&raw_local)
            } else if rpath.is_empty() {
                Self::cloud_root_of(&st).join(&name)
            } else {
                Self::cloud_root_of(&st).join(&name).join(&rpath)
            };
            Self::validate_local_locked(&st, &local, &name, &rpath, "")?;

            let rtype = st.remotes[&name].rtype.clone();
            let spec = providers::bisync_remote_spec(&name, &rtype, &rpath);
            let sample_link = paths::link_dir().join("00000000");
            if fsops::session_name_length(&spec, &sample_link.to_string_lossy()) > 250 {
                return Err(UserError::new(
                    "That cloud path is too long for bisync's state files; pick a folder higher up",
                ));
            }
            if size > 0 {
                let mut probe = local.clone();
                while !probe.exists() {
                    let Some(p) = probe.parent() else { break };
                    if p == probe {
                        break;
                    }
                    probe = p.to_path_buf();
                }
                if let Ok(free) = util::disk_free_bytes(&probe)
                    && size > free.saturating_sub(1 << 30)
                {
                    return Err(UserError::new(format!(
                        "Not enough free space: the folder is {}, {} is free there",
                        util::human_bytes(size as f64),
                        util::human_bytes(free as f64)
                    )));
                }
            }

            let fid = config::new_id();
            {
                let rc = Self::remote_cfg_mut(&mut st, &name);
                rc.mode = Some("sync".to_string());
                rc.enabled = Some(true);
                rc.stream = None;
                rc.folders.push(crate::config::FolderSpec {
                    id: fid.clone(),
                    path: rpath.clone(),
                    local: local.to_string_lossy().into_owned(),
                    paused: false,
                    label: None,
                    excludes: None,
                });
            }
            Self::save_cfg_locked(&st);
            st.st.folders.remove(&fid);
            (local, fid, st.cfg.work_offline)
        };

        self.rebuild_folders();
        {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(&fid) {
                f.next_due = 0.0;
            }
        }
        let local_str = local.to_string_lossy().into_owned();
        let local_c = local_str.clone();
        let merging = self
            .fs(move || fsops::dir_nonempty(&local_c), 5.0)
            .await
            .unwrap_or(false);
        self.wake_scheduler();
        self.mark();

        let shown = if rpath.is_empty() { "/" } else { &rpath };
        let mut msg = format!("Keeping {name}:{shown} on this device at {local_str}");
        if merging {
            msg.push_str(" (existing files there are merged; the newer copy of each file wins)");
        }
        if work_offline {
            msg.push_str(". It first syncs when you go back online");
        }
        Ok(json!({ "id": fid, "local": local_str, "message": msg }))
    }

    pub async fn cmd_remove_folder(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let (fid, remote, rpath, local, job_id) = {
            let st = self.state.lock().unwrap();
            let fid = Self::folder_id_from_args(&st, args)?;
            let f = &st.folders[&fid];
            (
                fid,
                f.remote.clone(),
                f.path.clone(),
                f.local.clone(),
                f.job_id,
            )
        };

        if job_id != 0 {
            self.cancel_sync(&fid, 45.0).await;
        }

        {
            let mut st = self.state.lock().unwrap();
            if let Some(rc) = st.cfg.remotes.get_mut(&remote) {
                rc.folders.retain(|x| x.id != fid);
            }
            Self::save_cfg_locked(&st);
        }
        self.rebuild_folders();
        {
            let st = self.state.lock().unwrap();
            config::save_state(&st.st);
        }
        let _ = fs::remove_dir_all(paths::bisync_dir(&fid));
        let _ = fs::remove_file(paths::link_dir().join(&fid));

        let shown = if rpath.is_empty() { "/" } else { &rpath };
        let mut message = format!(
            "Stopped keeping {remote}:{shown} local; the files in {local} were left in place"
        );
        if args.get("delete_local").and_then(Value::as_bool) == Some(true) {
            let Some(gio) = util::which("gio") else {
                return Err(UserError::new(
                    "Stopped syncing, but couldn't move the local copy to the trash (gio missing)",
                ));
            };
            let mut cmd = Command::new(gio);
            cmd.args(["trash", &local])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            let output = tokio::time::timeout(Duration::from_secs(120), cmd.output())
                .await
                .map_err(|_| UserError::new("Moving the local copy to the trash timed out"))?
                .map_err(|e| UserError::new(format!("Could not run gio: {e}")))?;
            if !output.status.success() {
                return Err(UserError::new(format!(
                    "Stopped syncing, but moving the local copy to the trash failed: {}",
                    util::clean_error(&String::from_utf8_lossy(&output.stderr), 300)
                )));
            }
            message = format!(
                "Stopped keeping {remote}:{shown} local and moved {local} to the trash"
            );
        }
        self.mark();
        Ok(json!({ "message": message }))
    }

    pub async fn cmd_pause_folder(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let paused = args.get("paused").and_then(Value::as_bool).unwrap_or(true);
        let (fid, message, resumed) = {
            let mut st = self.state.lock().unwrap();
            let fid = Self::folder_id_from_args(&st, args)?;
            let f = &st.folders[&fid];
            let name = if f.label.is_empty() {
                Self::folder_default_name_of(&st, f)
            } else {
                f.label.clone()
            };
            if paused == f.paused {
                return Ok(json!({
                    "message": format!("{name} is already {}", if paused { "paused" } else { "syncing" })
                }));
            }
            let remote = f.remote.clone();
            if let Some(rc) = st.cfg.remotes.get_mut(&remote) {
                for spec in &mut rc.folders {
                    if spec.id == fid {
                        spec.paused = paused;
                    }
                }
            }
            Self::save_cfg_locked(&st);

            let work_offline = st.cfg.work_offline;
            let f = st.folders.get_mut(&fid).unwrap();
            f.paused = paused;
            if paused {
                f.rerun = false;
                let has_job = f.job_id != 0;
                Self::persist_folder_locked(&mut st, &fid);
                let msg = if has_job {
                    format!(
                        "Paused {name} once the sync under way ends; nothing else syncs until you resume"
                    )
                } else {
                    format!("Paused {name}; nothing syncs until you resume")
                };
                (fid, msg, false)
            } else {
                Self::catch_up_folder(f);
                let msg = if !f.attention.is_empty() {
                    format!("Resumed {name}; it needs attention first")
                } else if work_offline {
                    format!("Resumed {name}; it syncs when you go back online")
                } else {
                    format!("Resumed {name}; catching up now")
                };
                (fid, msg, true)
            }
        };

        if resumed {
            self.ensure_watching(&fid);
            self.wake_scheduler();
        }
        self.mark();
        Ok(json!({ "message": message }))
    }

    pub fn catch_up_folder(f: &mut crate::daemon::types::Folder) {
        f.retry_at = 0.0;
        f.backoff = 0.0;
        f.next_due = 0.0;
        f.error.clear();
        f.error_kind.clear();
        f.asked_for = true;
        Self::forget_cursor_folder(f);
        Self::skip_settling(f);
    }

    pub fn stop_syncs_for_offline(self: &Arc<Self>) {
        let fids: Vec<String> = {
            let st = self.state.lock().unwrap();
            if !st.cfg.work_offline {
                return;
            }
            st.folders
                .values()
                .filter(|f| f.job_id != 0 && !f.stopping)
                .map(|f| f.id.clone())
                .collect()
        };
        for fid in fids {
            let d = Arc::clone(self);
            tokio::spawn(async move {
                d.cancel_sync(&fid, 45.0).await;
                {
                    let mut st = d.state.lock().unwrap();
                    if let Some(f) = st.folders.get_mut(&fid) {
                        Self::keep_changes_waiting_folder(f);
                        f.next_due = 0.0;
                    }
                    Self::persist_folder_locked(&mut st, &fid);
                }
                d.mark();
                d.wake_scheduler();
            });
        }
    }

    pub fn back_online_locked(&self, st: &mut DaemonState) -> usize {
        for d in st.drives.values_mut() {
            d.retry_at = 0.0;
            d.backoff = 0.0;
            if d.mount_state == "mounted" {
                d.error.clear();
                d.error_kind.clear();
            }
        }
        let now = util::now_unix();
        let mut paused = 0usize;
        for f in st.folders.values_mut() {
            if f.paused {
                paused += 1;
            } else if !f.error.is_empty() || f.retry_at > now {
                Self::catch_up_folder(f);
            }
        }
        paused
    }

    pub fn work_offline_changed(self: &Arc<Self>, was_offline: bool) -> String {
        let (now_offline, drive_names, has_active, paused, catching_up, watch_fids) = {
            let mut st = self.state.lock().unwrap();
            let now_off = st.cfg.work_offline;
            if now_off == was_offline {
                return format!(
                    "Work offline is already {}",
                    if was_offline { "on" } else { "off" }
                );
            }
            let dnames: Vec<String> = st.drives.keys().cloned().collect();
            if now_off {
                log_info!("working offline");
                Self::persist_all_folders_locked(&mut st);
                for f in st.folders.values_mut() {
                    f.rerun = false;
                }
                let active = st.folders.values().any(|f| f.job_id != 0)
                    || st.drives.values().any(|d| d.uploads > 0);
                (true, dnames, active, 0, false, Vec::new())
            } else {
                log_info!("back from working offline");
                let paused = self.back_online_locked(&mut st);
                let now = util::now_unix();
                let cu = st.folders.values().any(|f| {
                    f.job_id != 0 || Self::folder_due_at_of(&st, f, now) <= now + DEBOUNCE
                });
                let wf: Vec<String> = st
                    .folders
                    .values()
                    .filter(|f| !f.paused)
                    .map(|f| f.id.clone())
                    .collect();
                (false, dnames, false, paused, cu, wf)
            }
        };

        if now_offline {
            self.stop_syncs_for_offline();
            for name in drive_names {
                let d = Arc::clone(self);
                tokio::spawn(async move {
                    d.reconcile_drive(&name, true, false).await;
                });
            }
            if has_active {
                "Finishing what's under way, then working offline".to_string()
            } else {
                "Working offline; nothing connects until you go back online".to_string()
            }
        } else {
            for name in drive_names {
                let d = Arc::clone(self);
                tokio::spawn(async move {
                    d.reconcile_drive(&name, true, false).await;
                });
            }
            for fid in watch_fids {
                self.ensure_watching(&fid);
            }
            self.wake_scheduler();
            let base = if catching_up {
                "Back online; catching up now"
            } else {
                "Back online"
            };
            if paused > 0 {
                format!("{base} ({paused} paused)")
            } else {
                base.to_string()
            }
        }
    }

    pub async fn cmd_set_folder(&self, args: &Value) -> Result<Value, UserError> {
        {
            let mut st = self.state.lock().unwrap();
            let fid = Self::folder_id_from_args(&st, args)?;
            if let Some(lbl_val) = args.get("label") {
                let lbl = lbl_val.as_str().unwrap_or("").trim().to_string();
                let default_name = Self::folder_default_name_of(&st, &st.folders[&fid]);
                let remote = st.folders[&fid].remote.clone();
                let new_label = if lbl != default_name { lbl } else { String::new() };
                if let Some(f) = st.folders.get_mut(&fid) {
                    f.label = new_label.clone();
                }
                if let Some(rc) = st.cfg.remotes.get_mut(&remote) {
                    for spec in &mut rc.folders {
                        if spec.id == fid {
                            spec.label = if new_label.is_empty() {
                                None
                            } else {
                                Some(new_label.clone())
                            };
                        }
                    }
                }
            }
            Self::save_cfg_locked(&st);
        }
        self.mark();
        Ok(json!({ "message": "Saved" }))
    }

    pub async fn cmd_set_excludes(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let raw_pats: Vec<String> = args
            .get("patterns")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default();
        let patterns = filters::clean_patterns(&raw_pats).map_err(UserError::new)?;

        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            let (old_global, new_text) = {
                let st = self.state.lock().unwrap();
                let t = filters::with_excludes(&st.global_filters, &patterns);
                (st.global_filters.clone(), t)
            };
            if new_text != old_global {
                let fp = paths::filters_file();
                let bytes = new_text.into_bytes();
                self.fs(move || fsops::write_if_changed(&fp, &bytes, true), 5.0)
                    .await
                    .map_err(UserError::new)?
                    .map_err(|e| UserError::new(format!("Could not save filters.txt: {e}")))?;
            }
            let sig = self.filters_signature();
            self.state.lock().unwrap().filters_sig = sig;
            self.global_filters_changed();
            self.wake_scheduler();
            let excludes = {
                let st = self.state.lock().unwrap();
                filters::excludes_of(&st.global_filters)
            };
            return Ok(json!({
                "message": "Saved; folders using these patterns resync safely",
                "excludes": excludes,
            }));
        }

        let (fid, name, changed, out_excludes) = {
            let mut st = self.state.lock().unwrap();
            let fid = Self::folder_id_from_args(&st, args)?;
            let f = &st.folders[&fid];
            let name = if f.label.is_empty() {
                Self::folder_default_name_of(&st, f)
            } else {
                f.label.clone()
            };
            let remote = f.remote.clone();
            let changed = patterns != f.excludes;
            if changed {
                if let Some(rc) = st.cfg.remotes.get_mut(&remote) {
                    for spec in &mut rc.folders {
                        if spec.id == fid {
                            spec.excludes = if patterns.is_empty() {
                                None
                            } else {
                                Some(patterns.clone())
                            };
                        }
                    }
                }
                Self::save_cfg_locked(&st);
                if let Some(f) = st.folders.get_mut(&fid) {
                    f.excludes = patterns.clone();
                }
            }
            (fid, name, changed, patterns)
        };

        if changed {
            self.filters_changed(&fid);
            self.persist_folder(&fid);
            self.wake_scheduler();
        }
        let msg = if !out_excludes.is_empty() {
            format!("{name} uses its own never-synced patterns")
        } else {
            format!("{name} uses the global never-synced patterns")
        };
        Ok(json!({ "message": msg, "excludes": out_excludes }))
    }

    pub async fn cmd_sync_now(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let single_id = args.get("id").and_then(Value::as_str).unwrap_or("");
        let (to_watch, msg) = {
            let mut st = self.state.lock().unwrap();
            let targets: Vec<String> = if !single_id.is_empty() {
                vec![Self::folder_id_from_args(&st, args)?]
            } else {
                st.folders.keys().cloned().collect()
            };

            if st.cfg.work_offline {
                let m = "Working offline; nothing syncs until you go back online";
                if !single_id.is_empty() {
                    return Err(UserError::new(m));
                }
                return Ok(json!({ "message": m }));
            }

            if !single_id.is_empty() {
                let f = &st.folders[&targets[0]];
                let name = if f.label.is_empty() {
                    Self::folder_default_name_of(&st, f)
                } else {
                    f.label.clone()
                };
                if f.paused {
                    return Err(UserError::new(format!("{name} is paused; resume it to sync")));
                }
                if !f.attention.is_empty() {
                    return Err(UserError::new(format!("{name} needs attention first")));
                }
            }

            let mut paused = 0usize;
            let mut needs_you = 0usize;
            let mut to_watch = Vec::new();
            for fid in &targets {
                let f = st.folders.get_mut(fid).unwrap();
                if f.paused {
                    paused += 1;
                } else if !f.attention.is_empty() {
                    needs_you += 1;
                } else {
                    Self::catch_up_folder(f);
                    f.rerun = f.job_id != 0;
                    to_watch.push(fid.clone());
                }
            }

            let msg = if targets.is_empty() {
                "No folders are kept local".to_string()
            } else if paused == targets.len() {
                "All folders are paused; nothing to sync".to_string()
            } else {
                let mut skipped = Vec::new();
                if paused > 0 {
                    skipped.push(format!("{paused} paused"));
                }
                if needs_you > 0 {
                    skipped.push(format!(
                        "{needs_you} {} attention",
                        if needs_you == 1 { "needs" } else { "need" }
                    ));
                }
                if paused + needs_you == targets.len() {
                    format!("Nothing to sync: {}", skipped.join(", "))
                } else if skipped.is_empty() {
                    "Syncing now".to_string()
                } else {
                    format!("Syncing now ({})", skipped.join(", "))
                }
            };
            (to_watch, msg)
        };

        for fid in to_watch {
            self.ensure_watching(&fid);
        }
        self.wake_scheduler();
        self.mark();
        Ok(json!({ "message": msg }))
    }

    pub async fn cmd_resolve(&self, args: &Value) -> Result<Value, UserError> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        let (fid, create_missing_local) = {
            let st = self.state.lock().unwrap();
            let fid = Self::folder_id_from_args(&st, args)?;
            let f = &st.folders[&fid];
            match action {
                "force" => {
                    if (!f.resync_reason.is_empty() || !f.initialized)
                        && f.attention_code != "missing_local"
                    {
                        return Err(UserError::new(
                            "The sync state needs a Resync first; nothing will be deleted",
                        ));
                    }
                }
                "resync" | "dismiss" => {}
                _ => return Err(UserError::new("Unknown action")),
            }
            let cml = if f.attention_code == "missing_local"
                && (action == "resync" || action == "force")
            {
                Some(f.local.clone())
            } else {
                None
            };
            (fid, cml)
        };

        if let Some(local) = create_missing_local {
            self.fs(move || fs::create_dir_all(&local), 10.0)
                .await
                .map_err(UserError::new)?
                .map_err(|e| UserError::new(format!("Could not create local folder: {e}")))?;
        }

        let held = {
            let mut st = self.state.lock().unwrap();
            let f = st.folders.get_mut(&fid).unwrap();
            let was_missing = f.attention_code == "missing_local";
            if action == "force" {
                f.force_next = true;
            } else if action == "resync" {
                f.resync_reason = "manual".to_string();
                f.force_next = false;
                f.recovery_attempted = false;
            }
            if was_missing && (action == "resync" || action == "force") {
                f.resync_reason = "manual".to_string();
                f.force_next = false;
            }
            f.attention.clear();
            f.attention_code.clear();
            f.error.clear();
            f.error_kind.clear();
            f.retry_at = 0.0;
            f.backoff = 0.0;
            f.next_due = 0.0;
            f.asked_for = true;
            Self::forget_cursor_folder(f);
            Self::skip_settling(f);
            let h = Self::sync_held_of(&st, &st.folders[&fid]);
            Self::persist_folder_locked(&mut st, &fid);
            h
        };

        self.wake_scheduler();
        self.mark();
        let message = if action != "dismiss" && held {
            "It runs as soon as this folder syncs again"
        } else {
            match action {
                "force" => "Syncing anyway",
                "resync" => "Resyncing (nothing will be deleted)",
                _ => "Dismissed",
            }
        };
        Ok(json!({ "message": message }))
    }

    pub async fn cmd_clear_conflicts(&self, args: &Value) -> Result<Value, UserError> {
        {
            let mut st = self.state.lock().unwrap();
            let fid = Self::folder_id_from_args(&st, args)?;
            if let Some(f) = st.folders.get_mut(&fid) {
                f.conflicts.clear();
            }
            Self::persist_folder_locked(&mut st, &fid);
        }
        self.mark();
        Ok(json!({}))
    }
}
