//! Periodic work: engine checks, mount liveness, quotas, recent files, filter reload, backup pruning.

use crate::config::QuotaRecord;
use crate::daemon::fsops;
use crate::daemon::types::{
    Folder, LOOKING, QUOTA_TTL, RECENT_FRESH, RECENT_LIMIT, RECENT_TTL, RECENT_WATCHED_TTL,
    TICK_ACTIVE, TICK_BACKGROUND, TICK_IDLE, TransfersState, stats_speed,
};
use crate::daemon::{Daemon, DaemonState};
use crate::filters::Matcher;
use crate::recent::RecentFile;
use crate::{config, filters, log_info, log_warn, paths, recent, util};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

impl Daemon {
    pub async fn ticker(self: Arc<Self>) {
        while !self.is_stopping() {
            let interval = {
                let st = self.state.lock().unwrap();
                Self::tick_interval_locked(&st)
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs_f64(interval)) => {}
                _ = self.tick_now.notified() => {}
                _ = self.stop.notified() => return,
            }
            if self.is_stopping() {
                return;
            }
            self.tick().await;
        }
    }

    fn tick_interval_locked(st: &DaemonState) -> f64 {
        if st.folders.values().any(|f| f.job_id != 0)
            || st.transfers.count > 0
            || st.drives.values().any(|d| d.uploads > 0)
        {
            return TICK_ACTIVE;
        }
        if !st.clients.is_empty() && util::monotonic_secs() - st.looked_at < LOOKING {
            return TICK_IDLE;
        }
        TICK_BACKGROUND
    }

    async fn tick(self: &Arc<Self>) {
        let now = util::now_unix();
        let offset = util::boottime_offset();
        let online = util::has_default_route();
        let mut need_mark = false;
        let mut need_wake = false;
        let engine_running;
        let mut conf_changed = false;

        {
            let mut st = self.state.lock().unwrap();
            if offset - st.boot_offset > 20.0 {
                log_info!("resumed from suspend");
                st.boot_offset = offset;
                Self::on_resume_locked(&mut st, now);
                need_wake = true;
            }
            if online != st.online {
                st.online = online;
                log_info!("network {}", if online { "up" } else { "down" });
                if online {
                    Self::on_resume_locked(&mut st, now);
                    need_wake = true;
                }
                need_mark = true;
            }
            engine_running = st.engine_state == "running";
            if engine_running {
                conf_changed = Self::rclone_conf_signature_of(&st) != st.rclone_conf_sig;
            }
        }
        if need_mark {
            self.mark();
        }
        if need_wake {
            self.wake_scheduler();
        }
        if !engine_running {
            return;
        }
        if conf_changed {
            self.load_remotes().await;
        }

        let (mounted_before, vfs_list, engine_streaming) = {
            let st = self.state.lock().unwrap();
            let mb: HashMap<String, String> = st
                .drives
                .iter()
                .filter(|(_, d)| d.mount_state == "mounted")
                .map(|(n, d)| (n.clone(), d.mount_point.clone()))
                .collect();
            let vl: Vec<(String, String)> = mb
                .keys()
                .filter_map(|n| {
                    let fs = st.drives.get(n)?.mounted_fs.clone();
                    if fs.is_empty() {
                        None
                    } else {
                        Some((n.clone(), fs))
                    }
                })
                .collect();
            let es = st.drives.values().any(|d| {
                matches!(
                    d.mount_state.as_str(),
                    "mounting" | "mounted" | "unmounting"
                )
            });
            (mb, vl, es)
        };

        let mut calls: Vec<(&str, Value)> = Vec::new();
        if !mounted_before.is_empty() {
            calls.push(("mount/listmounts", json!({})));
        }
        for (_, fs) in &vfs_list {
            calls.push(("vfs/stats", json!({ "fs": fs })));
        }
        if engine_streaming {
            calls.push(("core/stats", json!({})));
        }

        let replies = if calls.is_empty() {
            Vec::new()
        } else {
            match self.rc_batch(calls, 5.0).await {
                Ok(r) => r,
                Err(_) => return,
            }
        };

        let mut iter = replies.into_iter();
        let mounts_reply = if !mounted_before.is_empty() {
            match iter.next() {
                Some(Ok(v)) => v,
                _ => return,
            }
        } else {
            json!({})
        };
        let mut vfs_replies: HashMap<String, Result<Value, crate::rc::RcError>> = HashMap::new();
        for (name, _) in &vfs_list {
            if let Some(res) = iter.next() {
                vfs_replies.insert(name.clone(), res);
            }
        }
        let stats_reply = if engine_streaming { iter.next() } else { None };

        let mut ours: HashSet<String> = HashSet::new();
        let mut kernel = HashMap::new();
        if !mounted_before.is_empty() {
            if let Some(arr) = mounts_reply.get("mountPoints").and_then(Value::as_array) {
                for m in arr {
                    if let Some(mp) = m.get("MountPoint").and_then(Value::as_str) {
                        ours.insert(mp.to_string());
                    }
                }
            }
            kernel = util::read_mountinfo();
        }

        let drive_names: Vec<String> = self.state.lock().unwrap().drives.keys().cloned().collect();
        let mut to_reconcile = Vec::new();

        for name in drive_names {
            let disappeared = {
                let st = self.state.lock().unwrap();
                st.drives.get(&name).and_then(|d| {
                    if d.mount_state == "mounted"
                        && mounted_before.get(&name) == Some(&d.mount_point)
                        && (!ours.contains(&d.mount_point) || !kernel.contains_key(&d.kernel_path))
                    {
                        Some((d.mount_point.clone(), ours.contains(&d.mount_point)))
                    } else {
                        None
                    }
                })
            };
            if let Some((mp, still_in_rclone)) = disappeared {
                log_warn!("mount of {name} disappeared");
                if still_in_rclone {
                    let _ = self
                        .rc("mount/unmount", json!({ "mountPoint": mp }), 10.0, None)
                        .await;
                }
                {
                    let mut st = self.state.lock().unwrap();
                    if let Some(d) = st.drives.get_mut(&name) {
                        d.mount_state = "off".to_string();
                        d.retry_at = 0.0;
                    }
                }
                self.mark();
            }

            let mounted_fs = {
                let st = self.state.lock().unwrap();
                st.drives.get(&name).and_then(|d| {
                    if d.mount_state == "mounted" {
                        Some(d.mounted_fs.clone())
                    } else {
                        None
                    }
                })
            };
            if let Some(mfs) = mounted_fs {
                let vfs_val = match vfs_replies.remove(&name) {
                    Some(Ok(v)) => Ok(v),
                    Some(Err(e)) => Err(e),
                    None => self.rc("vfs/stats", json!({ "fs": mfs }), 5.0, None).await,
                };
                if let Ok(v) = vfs_val
                    && let Some(dc) = v.get("diskCache")
                {
                    let uploads = dc
                        .get("uploadsInProgress")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        + dc
                            .get("uploadsQueued")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                    let bytes = dc.get("bytesUsed").and_then(Value::as_i64).unwrap_or(0);
                    let files = dc.get("files").and_then(Value::as_i64).unwrap_or(0);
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

                    let changed = {
                        let mut st = self.state.lock().unwrap();
                        if let Some(d) = st.drives.get_mut(&name) {
                            let c = (uploads, bytes, files)
                                != (d.uploads, d.cache_bytes, d.cache_files);
                            if c {
                                d.uploads = uploads;
                                d.cache_bytes = bytes;
                                d.cache_files = files;
                            }
                            if d.error_kind == "uploads_pending" && uploads == 0 {
                                d.retry_at = 0.0;
                            }
                            if d.meta_path.is_empty() && !meta.is_empty() {
                                d.meta_path = meta;
                                d.data_path = data;
                            }
                            c
                        } else {
                            false
                        }
                    };
                    if changed {
                        self.mark();
                    }
                }
            }

            let should_reconcile = {
                let st = self.state.lock().unwrap();
                let want = Self::wants_mount_of(&st, &name);
                st.drives.get(&name).is_some_and(|d| {
                    (want
                        && matches!(d.mount_state.as_str(), "off" | "waiting" | "error")
                        && d.retry_at <= now)
                        || (!want
                            && matches!(d.mount_state.as_str(), "mounted" | "error" | "waiting")
                            && d.retry_at <= now)
                })
            };
            if should_reconcile {
                to_reconcile.push(name);
            }
        }

        for name in to_reconcile {
            let d = Arc::clone(self);
            tokio::spawn(async move {
                d.reconcile_drive(&name, false, false).await;
            });
        }

        self.stop_syncs_for_offline();

        let active_fids: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.folders
                .values()
                .filter(|f| f.job_id != 0)
                .map(|f| f.id.clone())
                .collect()
        };
        for fid in active_fids {
            self.poll_job(&fid).await;
        }

        // Update overall transfers summary
        let mut moving: Vec<String> = Vec::new();
        let mut speed = 0i64;
        if engine_streaming {
            let stats_res = match stats_reply {
                Some(r) => r,
                None => self.rc("core/stats", json!({}), 5.0, None).await,
            };
            if let Ok(stats) = stats_res {
                if let Some(arr) = stats.get("transferring").and_then(Value::as_array) {
                    for t in arr {
                        if let Some(n) = t.get("name").and_then(Value::as_str) {
                            moving.push(n.to_string());
                        }
                    }
                }
                speed = stats_speed(&stats);
            }
        }

        let changed = {
            let mut st = self.state.lock().unwrap();
            for f in st.folders.values() {
                if f.job_id != 0 {
                    moving.extend(f.moving.iter().cloned());
                    speed += f
                        .progress
                        .get("speed")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                }
            }
            let names: Vec<String> = moving
                .iter()
                .take(3)
                .map(|n| {
                    let base = Path::new(n)
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| n.clone());
                    util::neutralize_controls(&base, false)
                })
                .collect();
            let next = TransfersState {
                count: moving.len(),
                speed,
                names,
            };
            if next != st.transfers {
                st.transfers = next;
                true
            } else {
                false
            }
        };
        if changed {
            self.mark();
        }
    }

    fn on_resume_locked(st: &mut DaemonState, now: f64) {
        for d in st.drives.values_mut() {
            if matches!(d.mount_state.as_str(), "waiting" | "error")
                && d.error_kind != "auth"
                && d.retry_at.is_finite()
            {
                d.retry_at = now + 3.0;
                d.backoff = 0.0;
            }
        }
        for f in st.folders.values_mut() {
            if f.attention.is_empty() {
                f.retry_at = if f.retry_at > 0.0 {
                    f.retry_at.min(now + 10.0)
                } else {
                    0.0
                };
                f.next_due = f.next_due.min(now + 10.0);
                f.backoff = 0.0;
            }
        }
        let drive_names: Vec<String> = st.drives.keys().cloned().collect();
        for name in drive_names {
            if let Some(q) = st.st.quota.get_mut(&name) {
                q.at = 0.0;
            }
        }
    }

    pub async fn slow_loop(self: Arc<Self>) {
        while !self.is_stopping() {
            self.sleep_or_stop(5.0).await;
            if self.is_stopping() {
                return;
            }
            self.maintain(util::now_unix()).await;
        }
    }

    async fn maintain(self: &Arc<Self>, now: f64) {
        let (engine_running, need_recent, can_quota, need_prune, backup_days, backups_stale) = {
            let st = self.state.lock().unwrap();
            let er = st.engine_state == "running";
            let nr = now >= st.recent_due
                && (now - st.recent_at >= RECENT_TTL || st.recent_due > 0.0);
            let cq = st.online && !st.cfg.work_offline;
            let np = now - st.backups_pruned > 6.0 * 3600.0;
            (er, nr, cq, np, st.cfg.backup_days, st.backups_stale)
        };
        if !engine_running {
            return;
        }
        if need_recent {
            self.refresh_recent().await;
        }
        if can_quota {
            self.refresh_quotas(now, None).await;
        }

        let sig = self.filters_signature();
        let sig_changed = {
            let mut st = self.state.lock().unwrap();
            if sig != st.filters_sig {
                st.filters_sig = sig;
                true
            } else {
                false
            }
        };
        if sig_changed {
            self.global_filters_changed();
        }

        let mut check_backup_count = backups_stale;
        if need_prune {
            self.state.lock().unwrap().backups_pruned = now;
            let root = paths::backup_root().to_string_lossy().into_owned();
            let _ = self
                .fs(move || fsops::prune_backups(&root, backup_days), 120.0)
                .await;
            self.state.lock().unwrap().backups_stale = true;
            check_backup_count = true;
        }

        if check_backup_count {
            self.state.lock().unwrap().backups_stale = false;
            let root = paths::backup_root().to_string_lossy().into_owned();
            if let Ok(count) = self
                .fs(move || fsops::count_files(&root, 10_000), 20.0)
                .await
            {
                let changed = {
                    let mut st = self.state.lock().unwrap();
                    if count != st.backup_files {
                        st.backup_files = count;
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    self.mark();
                }
            }
        }
    }

    pub fn filters_signature(&self) -> Option<(u64, u64, i64, i64)> {
        fs::metadata(paths::filters_file()).ok().map(|m| {
            (
                m.ino(),
                m.size(),
                m.mtime() * 1_000_000_000 + m.mtime_nsec(),
                m.ctime() * 1_000_000_000 + m.ctime_nsec(),
            )
        })
    }

    pub fn read_global_filters_locked(st: &mut DaemonState) {
        st.global_filters = fs::read_to_string(paths::filters_file()).unwrap_or_default();
        st.global_md5 = filters::digest(&st.global_filters);
    }

    pub fn global_filters_changed(self: &Arc<Self>) {
        let affected: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            let old = st.global_md5.clone();
            Self::read_global_filters_locked(&mut st);
            if st.global_md5 == old {
                return;
            }
            log_info!("filters changed: next syncs of folders using them are resyncs");
            st.st.filters_md5 = st.global_md5.clone();
            st.folders
                .values()
                .filter(|f| f.excludes.is_empty())
                .map(|f| f.id.clone())
                .collect()
        };
        for fid in affected {
            self.filters_changed(&fid);
        }
        self.persist_all_folders();
    }

    pub fn filters_of_locked(st: &DaemonState, f: &Folder) -> (PathBuf, String) {
        let (path, mut text) = if !f.excludes.is_empty() {
            (
                paths::folder_filters_file(&f.id),
                filters::override_text(&f.excludes),
            )
        } else {
            (paths::filters_file(), st.global_filters.clone())
        };
        if f.path.is_empty()
            && let Some(rc) = st.cfg.remotes.get(&f.remote)
            && rc.folder_mode() == "exclude"
            && !rc.folder_selection.is_empty()
        {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            for sel in &rc.folder_selection {
                text.push_str(&format!("- /{sel}\n- /{sel}/**\n"));
            }
        }
        (path, text)
    }

    pub fn matcher_for(st: &mut DaemonState, fid: &str) -> Matcher {
        let (key, text) = {
            let Some(f) = st.folders.get(fid) else {
                return Matcher::new("");
            };
            let drive_key = st
                .cfg
                .remotes
                .get(&f.remote)
                .map(|rc| format!("{}:{}", rc.folder_mode(), rc.folder_selection.join(",")))
                .unwrap_or_default();
            let base_key = if f.excludes.is_empty() {
                st.global_md5.clone()
            } else {
                f.excludes.join("\n")
            };
            let k = format!("{base_key}|{drive_key}");
            if let Some((cached_key, cached_m)) = st.matchers.get(fid)
                && *cached_key == k
            {
                return cached_m.clone();
            }
            let (_, t) = Self::filters_of_locked(st, f);
            (k, t)
        };
        let m = Matcher::new(&text);
        st.matchers.insert(fid.to_string(), (key, m.clone()));
        m
    }

    pub fn check_filters_locked(st: &mut DaemonState, fid: &str) {
        let md5 = {
            let Some(f) = st.folders.get(fid) else {
                return;
            };
            filters::digest(&Self::filters_of_locked(st, f).1)
        };
        let Some(f) = st.folders.get_mut(fid) else {
            return;
        };
        if !f.initialized || f.filters_md5.is_empty() {
            if f.filters_md5.is_empty() {
                f.filters_md5 = md5;
            }
            return;
        }
        if md5 != f.filters_md5 {
            if f.resync_reason.is_empty() {
                f.resync_reason = "filters".to_string();
            }
        } else if f.resync_reason == "filters" {
            f.resync_reason.clear();
        }
    }

    pub fn filters_changed(self: &Arc<Self>, fid: &str) {
        let rewatch = {
            let mut st = self.state.lock().unwrap();
            Self::check_filters_locked(&mut st, fid);
            if let Some(f) = st.folders.get_mut(fid) {
                Self::forget_cursor_folder(f);
            }
            st.folders.get(fid).is_some_and(|f| f.watching) || st.folder_wds.contains_key(fid)
        };
        if rewatch {
            self.unwatch_folder(fid);
            self.watch_folder(fid);
        }
        self.mark();
    }

    async fn refresh_quotas(&self, now: f64, only: Option<&str>) {
        let remotes: Vec<String> = self.state.lock().unwrap().remotes.keys().cloned().collect();
        for name in remotes {
            if let Some(target) = only
                && target != name
            {
                continue;
            }
            let should_fetch = {
                let mut st = self.state.lock().unwrap();
                let q = st.st.quota.get(&name).cloned().unwrap_or_default();
                let skip = (q.unsupported && now - q.at < 24.0 * 3600.0)
                    || (only.is_none() && now - q.at < QUOTA_TTL);
                if skip {
                    false
                } else if let Some(d) = st.drives.get_mut(&name) {
                    if d.quota_busy {
                        false
                    } else {
                        d.quota_busy = true;
                        true
                    }
                } else {
                    false
                }
            };
            if !should_fetch {
                continue;
            }

            let res = self
                .rc(
                    "operations/about",
                    json!({ "fs": format!("{name}:") }),
                    30.0,
                    None,
                )
                .await;

            let mut marked = false;
            {
                let mut st = self.state.lock().unwrap();
                if let Some(d) = st.drives.get_mut(&name) {
                    d.quota_busy = false;
                }
                match res {
                    Ok(about) => {
                        let total = about.get("total").and_then(Value::as_i64).unwrap_or(0);
                        let used = about.get("used").and_then(Value::as_i64).unwrap_or(0);
                        let free = about.get("free").and_then(Value::as_i64).unwrap_or(0);
                        let rec = if total > 0 && total < (1i64 << 50) {
                            QuotaRecord {
                                total,
                                used,
                                free,
                                at: now,
                                unsupported: false,
                            }
                        } else if used > 0 {
                            QuotaRecord {
                                total: 0,
                                used,
                                free,
                                at: now,
                                unsupported: false,
                            }
                        } else {
                            QuotaRecord {
                                unsupported: true,
                                at: now,
                                ..Default::default()
                            }
                        };
                        st.st.quota.insert(name.clone(), rec);
                        config::save_state(&st.st);
                        marked = true;
                    }
                    Err(e) => {
                        let lower = e.message.to_lowercase();
                        if lower.contains("doesn't support about")
                            || lower.contains("not supported")
                        {
                            st.st.quota.insert(
                                name.clone(),
                                QuotaRecord {
                                    unsupported: true,
                                    at: now,
                                    ..Default::default()
                                },
                            );
                        } else {
                            let mut q = st.st.quota.get(&name).cloned().unwrap_or_default();
                            q.at = now - QUOTA_TTL + 300.0;
                            st.st.quota.insert(name.clone(), q);
                        }
                    }
                }
            }
            if marked {
                self.mark();
            }
        }
    }

    pub fn recent_changed(&self, key: &str, delay: f64) {
        let now = util::now_unix();
        let mut st = self.state.lock().unwrap();
        st.recent_stale.insert(key.to_string());
        let candidate = now + delay;
        st.recent_due = if st.recent_due > 0.0 {
            st.recent_due.min(candidate)
        } else {
            candidate
        };
    }

    async fn refresh_recent(&self) {
        enum ScanTask {
            Vfs {
                meta: String,
                data: String,
                mp: String,
                remote: String,
            },
            Local {
                local: String,
                remote: String,
                rpath: String,
                matcher: Matcher,
            },
        }

        let now = util::now_unix();
        let (everything, tasks) = {
            let mut st = self.state.lock().unwrap();
            let everything = now - st.recent_at >= RECENT_TTL;
            let mut sources: HashMap<String, ScanTask> = HashMap::new();
            let mut oldest: HashMap<String, f64> = HashMap::new();

            for d in st.drives.values() {
                if d.mount_state == "mounted" && !d.meta_path.is_empty() {
                    sources.insert(
                        format!("drive:{}", d.name),
                        ScanTask::Vfs {
                            meta: d.meta_path.clone(),
                            data: d.data_path.clone(),
                            mp: d.mount_point.clone(),
                            remote: d.name.clone(),
                        },
                    );
                }
            }

            let folder_infos: Vec<(String, String, String, String, bool)> = st
                .folders
                .values()
                .filter(|f| f.initialized)
                .map(|f| {
                    (
                        f.id.clone(),
                        f.local.clone(),
                        f.remote.clone(),
                        f.path.clone(),
                        f.watching && f.watch_complete && f.watch_pending == 0,
                    )
                })
                .collect();

            for (fid, local, remote, rpath, fully_watched) in folder_infos {
                let key = format!("folder:{fid}");
                let matcher = Self::matcher_for(&mut st, &fid);
                sources.insert(
                    key.clone(),
                    ScanTask::Local {
                        local,
                        remote,
                        rpath,
                        matcher,
                    },
                );
                if fully_watched {
                    oldest.insert(key, RECENT_WATCHED_TTL);
                }
            }

            st.recent_groups.retain(|k, _| sources.contains_key(k));

            let mut to_scan: Vec<(String, ScanTask)> = Vec::new();
            for (key, task) in sources {
                let stale = st.recent_stale.contains(&key);
                let missing = !st.recent_groups.contains_key(&key);
                let expired = everything
                    && st
                        .recent_groups
                        .get(&key)
                        .is_some_and(|(at, _)| {
                            now - *at >= oldest.get(&key).copied().unwrap_or(RECENT_FRESH)
                        });
                if stale || missing || expired {
                    to_scan.push((key, task));
                }
            }
            st.recent_stale.clear();
            (everything, to_scan)
        };

        if !tasks.is_empty() {
            let keys_for_retry: Vec<String> = tasks.iter().map(|(k, _)| k.clone()).collect();
            let scanned = self
                .fs(
                    move || {
                        let mut out = HashMap::new();
                        for (key, task) in tasks {
                            let items = match task {
                                ScanTask::Vfs {
                                    meta,
                                    data,
                                    mp,
                                    remote,
                                } => recent::from_vfs_cache(&meta, &data, &mp, &remote, RECENT_LIMIT),
                                ScanTask::Local {
                                    local,
                                    remote,
                                    rpath,
                                    matcher,
                                } => recent::from_local_folder(
                                    &local,
                                    &remote,
                                    &rpath,
                                    RECENT_LIMIT,
                                    Some(|rel: &str, is_dir: bool| {
                                        matcher.ignored_entry(rel, is_dir)
                                    }),
                                ),
                            };
                            out.insert(key, items);
                        }
                        out
                    },
                    30.0,
                )
                .await;

            match scanned {
                Ok(found) => {
                    let mut st = self.state.lock().unwrap();
                    for (k, items) in found {
                        st.recent_groups.insert(k, (now, items));
                    }
                }
                Err(_) => {
                    let mut st = self.state.lock().unwrap();
                    for k in keys_for_retry {
                        st.recent_stale.insert(k);
                    }
                    return;
                }
            }
        }

        let changed = {
            let mut st = self.state.lock().unwrap();
            if everything {
                st.recent_at = now;
            }
            if st.recent_stale.is_empty() {
                st.recent_due = 0.0;
            }
            let merged: Vec<RecentFile> = recent::merge(
                st.recent_groups.values().map(|(_, items)| items),
                RECENT_LIMIT,
            )
            .into_iter()
            .map(|mut item| {
                item.name = util::neutralize_controls(&item.name, false);
                item.folder = util::neutralize_controls(&item.folder, false);
                item
            })
            .collect();
            if merged != st.recent {
                st.recent = merged;
                true
            } else {
                false
            }
        };
        if changed {
            self.mark();
        }
    }
}
