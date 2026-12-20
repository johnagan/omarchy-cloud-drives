//! Folders kept local: scheduling, starting bisync jobs, polling progress, diagnosing failures.

use crate::config::SavedFolderState;
use crate::daemon::fsops;
use crate::daemon::types::{
    BISYNC_RETRIES, BISYNC_RETRY_SLEEP, CHANGED_MAX_BACKOFF, CHANGED_RETRY, DEBOUNCE,
    FOLLOWUP_DEBOUNCE, Folder, MAX_DIRTY_WAIT, MAX_SYNC_JOBS, NETWORK_MAX_BACKOFF,
    SCHEDULER_MAX_SLEEP, SYNC_STATS_GROUP, parse_conflicts, stats_speed,
};
use crate::daemon::{Daemon, DaemonState};
use crate::sync_failure::{Action, Diagnosis, Run};
use crate::{bisync, config, filters, log_info, log_warn, paths, providers, sync_failure, util};
use chrono::Local;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

impl Daemon {
    pub fn rebuild_folders(self: &Arc<Self>) {
        let now = util::now_unix();
        let (to_watch, to_rewatch, to_unwatch, filters_changed_fids) = {
            let mut st = self.state.lock().unwrap();
            let mut seen = HashSet::new();
            let mut to_watch = Vec::new();
            let mut to_rewatch = Vec::new();
            let mut filters_changed_fids = Vec::new();

            let specs: Vec<(String, crate::config::FolderSpec)> = st
                .cfg
                .remotes
                .iter()
                .flat_map(|(rname, r)| {
                    r.folders
                        .iter()
                        .map(move |spec| (rname.clone(), spec.clone()))
                })
                .collect();

            for (rname, spec) in specs {
                let fid = spec.id.clone();
                seen.insert(fid.clone());
                if !st.folders.contains_key(&fid) {
                    let saved = st.st.folders.get(&fid).cloned().unwrap_or_default();
                    let mut f = Folder::new(
                        fid.clone(),
                        rname,
                        spec.path,
                        paths::expand(&spec.local).to_string_lossy().into_owned(),
                        spec.paused,
                        spec.label.unwrap_or_default(),
                        spec.excludes.unwrap_or_default(),
                    );
                    f.initialized = saved.initialized;
                    f.last_sync = saved.last_sync;
                    f.last_changes = saved.last_changes;
                    f.expected_checks = saved.expected_checks;
                    f.conflicts = saved.conflicts.into_iter().take(20).collect();
                    f.attention = saved.attention;
                    f.attention_code = saved.attention_code;
                    f.error = saved.error;
                    f.error_kind = saved.error_kind;
                    f.resync_reason = saved.resync_reason;
                    f.recovery_attempted = saved.recovery_attempted;
                    if saved.local_changes {
                        f.dirty_since = now;
                        f.last_event = now;
                    }
                    f.filters_md5 = if !saved.filters_md5.is_empty() {
                        saved.filters_md5
                    } else {
                        st.legacy_filters_md5.clone()
                    };
                    if st.st.filters_changed == Some(true) {
                        f.filters_md5 = "changed".to_string();
                    }
                    let count = st.folders.len();
                    f.next_due = now + 5.0 + (count as f64) * 2.0;
                    st.folders.insert(fid.clone(), f);
                    Self::check_filters_locked(&mut st, &fid);
                    to_watch.push(fid);
                } else {
                    let new_excludes = spec.excludes.unwrap_or_default();
                    let new_local = paths::expand(&spec.local).to_string_lossy().into_owned();
                    let (changed, local_changed) = {
                        let f = st.folders.get_mut(&fid).unwrap();
                        f.paused = spec.paused;
                        f.label = spec.label.unwrap_or_default();
                        let lc = f.local != new_local;
                        if lc {
                            f.local = new_local;
                        }
                        let c = if new_excludes != f.excludes {
                            f.excludes = new_excludes;
                            true
                        } else {
                            false
                        };
                        (c, lc)
                    };
                    if changed {
                        filters_changed_fids.push(fid.clone());
                    }
                    if local_changed {
                        to_rewatch.push(fid);
                    }
                }
            }
            st.st.filters_changed = None;
            let to_unwatch: Vec<String> = st
                .folders
                .keys()
                .filter(|k| !seen.contains(*k))
                .cloned()
                .collect();
            (to_watch, to_rewatch, to_unwatch, filters_changed_fids)
        };

        for fid in to_watch {
            self.watch_folder(&fid);
        }
        for fid in to_rewatch {
            self.unwatch_folder(&fid);
            self.watch_folder(&fid);
        }
        for fid in filters_changed_fids {
            self.filters_changed(&fid);
        }
        for fid in to_unwatch {
            self.unwatch_folder(&fid);
            let mut st = self.state.lock().unwrap();
            st.matchers.remove(&fid);
            st.folders.remove(&fid);
            st.st.folders.remove(&fid);
        }
    }

    pub fn folder_record(f: &Folder) -> SavedFolderState {
        SavedFolderState {
            initialized: f.initialized,
            last_sync: f.last_sync,
            last_changes: f.last_changes,
            expected_checks: f.expected_checks,
            conflicts: f.conflicts.iter().take(20).cloned().collect(),
            attention: f.attention.clone(),
            attention_code: f.attention_code.clone(),
            error: f.error.clone(),
            error_kind: f.error_kind.clone(),
            filters_md5: f.filters_md5.clone(),
            resync_reason: f.resync_reason.clone(),
            recovery_attempted: f.recovery_attempted,
            local_changes: f.dirty_since > 0.0 && !f.followup_only,
        }
    }

    pub fn persist_folder_locked(st: &mut DaemonState, fid: &str) {
        let Some(rec) = st.folders.get(fid).map(Self::folder_record) else {
            return;
        };
        st.st.folders.insert(fid.to_string(), rec);
        config::save_state(&st.st);
    }

    pub fn persist_folder(&self, fid: &str) {
        let mut st = self.state.lock().unwrap();
        Self::persist_folder_locked(&mut st, fid);
    }

    pub fn persist_all_folders_locked(st: &mut DaemonState) {
        let records: Vec<(String, SavedFolderState)> = st
            .folders
            .iter()
            .map(|(k, f)| (k.clone(), Self::folder_record(f)))
            .collect();
        for (k, rec) in records {
            st.st.folders.insert(k, rec);
        }
        config::save_state(&st.st);
    }

    pub fn persist_all_folders(&self) {
        let mut st = self.state.lock().unwrap();
        Self::persist_all_folders_locked(&mut st);
    }

    pub fn sync_held_of(st: &DaemonState, f: &Folder) -> bool {
        f.paused
            || st.cfg.work_offline
            || !st
                .cfg
                .remotes
                .get(&f.remote)
                .is_some_and(|rc| rc.is_sync() && rc.is_enabled())
    }

    fn folder_blocked_of(st: &DaemonState, f: &Folder) -> bool {
        Self::sync_held_of(st, f)
            || f.job_id != 0
            || !f.attention.is_empty()
            || !f.asking_cloud.is_empty()
    }

    pub fn settled_at(f: &Folder) -> f64 {
        (f.last_event + DEBOUNCE).min(f.dirty_since.max(f.retry_at) + MAX_DIRTY_WAIT)
    }

    pub fn skip_settling(f: &mut Folder) {
        if f.dirty_since > 0.0 {
            f.last_event = f.last_event.min(util::now_unix() - DEBOUNCE);
        }
    }

    fn folder_due_of(st: &DaemonState, f: &Folder, now: f64) -> bool {
        if Self::folder_blocked_of(st, f) {
            return false;
        }
        if f.retry_at > now {
            return false;
        }
        if f.dirty_since > 0.0 {
            return now >= Self::settled_at(f);
        }
        if !f.initialized || !f.resync_reason.is_empty() || f.force_next {
            return true;
        }
        now >= f.next_due
    }

    pub fn folder_due_at_of(st: &DaemonState, f: &Folder, now: f64) -> f64 {
        if Self::folder_blocked_of(st, f) || !st.remotes.contains_key(&f.remote) {
            return f64::INFINITY;
        }
        let at = if f.dirty_since > 0.0 {
            Self::settled_at(f)
        } else if !f.initialized || !f.resync_reason.is_empty() || f.force_next {
            now
        } else {
            f.next_due
        };
        at.max(f.retry_at)
    }

    fn scheduler_sleep_locked(st: &DaemonState, now: f64) -> f64 {
        let due_at = st
            .folders
            .values()
            .map(|f| Self::folder_due_at_of(st, f, now))
            .fold(f64::INFINITY, f64::min);
        if due_at <= now {
            return 1.0;
        }
        (due_at - now).clamp(0.05, SCHEDULER_MAX_SLEEP)
    }

    pub async fn scheduler(self: Arc<Self>) {
        let mut sleep = SCHEDULER_MAX_SLEEP;
        while !self.is_stopping() {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs_f64(sleep)) => {}
                _ = self.wake.notified() => {}
                _ = self.stop.notified() => return,
            }
            if self.is_stopping() {
                return;
            }
            sleep = SCHEDULER_MAX_SLEEP;
            let running = self.state.lock().unwrap().engine_state == "running";
            if !running {
                continue;
            }
            self.start_due_folders().await;
            let now = util::now_unix();
            let st = self.state.lock().unwrap();
            sleep = Self::scheduler_sleep_locked(&st, now);
        }
    }

    async fn start_due_folders(self: &Arc<Self>) {
        let now = util::now_unix();
        let (mut running_count, order) = {
            let st = self.state.lock().unwrap();
            let rc = st
                .folders
                .values()
                .filter(|f| f.job_id != 0 || f.asking_cloud == "cursor")
                .count();
            let mut list: Vec<(bool, bool, f64, String)> = st
                .folders
                .values()
                .map(|f| (f.dirty_since == 0.0, f.initialized, f.next_due, f.id.clone()))
                .collect();
            list.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then(a.1.cmp(&b.1))
                    .then(a.2.total_cmp(&b.2))
            });
            (rc, list.into_iter().map(|t| t.3).collect::<Vec<_>>())
        };

        for fid in order {
            if running_count >= MAX_SYNC_JOBS {
                break;
            }
            let due = {
                let st = self.state.lock().unwrap();
                st.folders.get(&fid).is_some_and(|f| {
                    Self::folder_due_of(&st, f, now) && st.remotes.contains_key(&f.remote)
                })
            };
            if !due {
                continue;
            }
            if let Some(kind) = self.ask_cloud_first(&fid, now) {
                if kind == "cursor" {
                    running_count += 1;
                }
                continue;
            }
            match self.start_sync(&fid).await {
                Ok(true) => running_count += 1,
                Ok(false) => {}
                Err(err_msg) => {
                    let should_log = {
                        let mut st = self.state.lock().unwrap();
                        if let Some(f) = st.folders.get_mut(&fid) {
                            let changed = f.error != err_msg;
                            f.error = err_msg.clone();
                            f.error_kind = "other".to_string();
                            f.retry_at = now + 15.0;
                            changed
                        } else {
                            false
                        }
                    };
                    if should_log {
                        log_warn!("could not start sync of {fid}: {err_msg}");
                    }
                    self.mark();
                }
            }
        }
    }

    async fn start_sync(self: &Arc<Self>, fid: &str) -> Result<bool, String> {
        let now = util::now_unix();
        let (
            local,
            initialized,
            remote,
            rpath,
            rtype,
            excludes,
            resync_reason,
            force_next,
            filters_path,
            filters_text,
        ) = {
            let st = self.state.lock().unwrap();
            let Some(f) = st.folders.get(fid) else {
                return Ok(false);
            };
            let rtype = st
                .remotes
                .get(&f.remote)
                .map(|r| r.rtype.clone())
                .unwrap_or_default();
            let (fp, ft) = Self::filters_of_locked(&st, f);
            (
                f.local.clone(),
                f.initialized,
                f.remote.clone(),
                f.path.clone(),
                rtype,
                f.excludes.clone(),
                f.resync_reason.clone(),
                f.force_next,
                fp,
                ft,
            )
        };

        let local_c = local.clone();
        let exists = self
            .fs(move || Path::new(&local_c).is_dir(), 5.0)
            .await
            .unwrap_or(false);
        if !exists {
            if initialized {
                self.folder_attention(
                    fid,
                    "missing_local",
                    &format!(
                        "The local folder {local} is missing. Restore it, or re-download with Resync."
                    ),
                );
                return Ok(false);
            }
            let local_mk = local.clone();
            self.fs(move || fs::create_dir_all(&local_mk), 10.0)
                .await?
                .map_err(|e| format!("Can't use {local}: {e}"))?;
        }

        let fid_s = fid.to_string();
        let local_lnk = local.clone();
        let link = self
            .fs(move || fsops::ensure_link(&fid_s, &local_lnk), 5.0)
            .await?
            .map_err(|e| format!("Can't prepare sync link: {e}"))?;

        if !excludes.is_empty() {
            let fp_c = filters_path.clone();
            let ft_bytes = filters_text.as_bytes().to_vec();
            self.fs(
                move || fsops::write_if_changed(&fp_c, &ft_bytes, false),
                5.0,
            )
            .await?
            .map_err(|e| format!("Can't write folder filters: {e}"))?;
        }

        let run_md5 = filters::digest(&filters_text);
        let fid_f = fid.to_string();
        let ft_c = filters_text.clone();
        let fp_src = filters_path.clone();
        let rclone_filters = self
            .fs(move || fsops::rclone_filters(&fid_f, &ft_c, &fp_src), 5.0)
            .await?
            .map_err(|e| format!("Can't use {}: {e}", filters_path.display()))?;

        let workdir = paths::ensure_private_dir(&paths::bisync_dir(fid))
            .map_err(|e| format!("Can't create bisync dir: {e}"))?;
        let today = Local::now().format("%Y-%m-%d").to_string();
        let backup_dir = paths::backup_dir(fid).join(today);

        let do_resync = !initialized || !resync_reason.is_empty();
        let mut params = Map::new();
        params.insert(
            "path1".into(),
            Value::String(providers::bisync_remote_spec(&remote, &rtype, &rpath)),
        );
        params.insert("path2".into(), Value::String(link));
        params.insert(
            "workdir".into(),
            Value::String(workdir.to_string_lossy().into_owned()),
        );
        params.insert(
            "filtersFile".into(),
            Value::String(rclone_filters.to_string_lossy().into_owned()),
        );
        params.insert("createEmptySrcDirs".into(), Value::Bool(true));
        params.insert("compare".into(), Value::String("size,modtime".into()));
        params.insert("conflictResolve".into(), Value::String("newer".into()));
        params.insert("conflictLoser".into(), Value::String("num".into()));
        params.insert("conflictSuffix".into(), Value::String("conflict".into()));
        params.insert("resilient".into(), Value::Bool(true));
        params.insert("recover".into(), Value::Bool(true));
        params.insert("maxLock".into(), Value::String("5m".into()));
        params.insert("maxDelete".into(), Value::from(50));
        params.insert(
            "backupDir2".into(),
            Value::String(backup_dir.to_string_lossy().into_owned()),
        );
        params.insert("_async".into(), Value::Bool(true));
        params.insert("_group".into(), Value::String(SYNC_STATS_GROUP.into()));
        params.insert(
            "_config".into(),
            json!({
                "SuffixKeepExtension": true,
                "Retries": BISYNC_RETRIES,
                "RetriesInterval": format!("{BISYNC_RETRY_SLEEP}s"),
            }),
        );
        if do_resync {
            params.insert("resync".into(), Value::Bool(true));
            params.insert("resyncMode".into(), Value::String("newer".into()));
        }
        if force_next {
            params.insert("force".into(), Value::Bool(true));
        }

        let seen = {
            let mut st = self.state.lock().unwrap();
            let Some(f) = st.folders.get_mut(fid) else {
                return Ok(false);
            };
            f.run_filters_md5 = run_md5;
            f.run_resync = do_resync;
            f.run_forced = force_next;
            let persist_recovery = do_resync && f.resync_reason == "recover";
            if persist_recovery {
                f.recovery_attempted = true;
            }
            f.cursor = None;
            let seen = f.last_event;
            if persist_recovery {
                Self::persist_folder_locked(&mut st, fid);
            }
            seen
        };

        let worker = self.start_worker(fid).await?;
        let res = match self
            .rc("sync/bisync", Value::Object(params), 30.0, Some(&worker.rcc))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                self.stop_worker(fid).await;
                return Err(format!(
                    "Could not start the sync: {}",
                    util::clean_error(&e.message, 300)
                ));
            }
        };

        let job_id = res.get("jobid").and_then(Value::as_i64).unwrap_or(0);
        {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.job_id = job_id;
                f.job_started = now;
                f.progress.clear();
                f.run_had_changes = f.dirty_since > 0.0 && !f.followup_only;
                f.dirty_since = 0.0;
                f.dirty_during_run = f.last_event != seen;
                f.followup_only = false;
                f.force_next = false;
                f.asked_for = false;
            }
        }
        log_info!(
            "sync {fid} ({remote}:{rpath}) started{}",
            if do_resync { " [resync]" } else { "" }
        );

        // Quick follow-up ticks since most no-op syncs finish in milliseconds
        for ms in [0u64, 300, 1000] {
            let d = Arc::clone(self);
            tokio::spawn(async move {
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                d.tick_now.notify_one();
            });
        }
        self.mark();
        Ok(job_id != 0)
    }

    pub async fn poll_job(self: &Arc<Self>, fid: &str) {
        let (job, stopping) = {
            let st = self.state.lock().unwrap();
            match st.folders.get(fid) {
                Some(f) => (f.job_id, f.stopping),
                None => return,
            }
        };
        if stopping || job == 0 {
            return;
        }

        let alive = self.is_worker_alive(fid).await;
        let mut lost = !alive;
        let mut js = Value::Null;

        if !lost {
            match self
                .rc_worker(fid, "job/status", json!({ "jobid": job }), 5.0)
                .await
            {
                Ok(v) => js = v,
                Err(e) => {
                    if e.unavailable || e.message.to_lowercase().contains("not found") {
                        lost = true;
                    } else {
                        return;
                    }
                }
            }
        }

        // Check if cancelled meanwhile
        {
            let st = self.state.lock().unwrap();
            if st
                .folders
                .get(fid)
                .is_none_or(|f| f.job_id != job || f.stopping)
            {
                return;
            }
        }

        if lost {
            log_warn!("sync {fid} lost its rclone process; retrying");
            self.stop_worker(fid).await;
            {
                let mut st = self.state.lock().unwrap();
                if let Some(f) = st.folders.get_mut(fid) {
                    f.job_id = 0;
                    f.progress.clear();
                    f.moving.clear();
                    f.backoff = (f.backoff * 2.0).max(5.0).min(300.0);
                    f.retry_at = util::now_unix() + f.backoff;
                    if f.backoff > 5.0 {
                        f.error = "rclone keeps stopping during this sync; see the log".to_string();
                        f.error_kind = "other".to_string();
                    }
                    Self::keep_changes_waiting_folder(f);
                }
            }
            self.mark();
            return;
        }

        if js.get("finished").and_then(Value::as_bool) != Some(true) {
            let Ok(stats) = self
                .rc_worker(
                    fid,
                    "core/stats",
                    json!({ "group": SYNC_STATS_GROUP }),
                    5.0,
                )
                .await
            else {
                return;
            };
            let transferring = stats
                .get("transferring")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let moving: Vec<String> = transferring
                .iter()
                .map(|t| {
                    t.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                })
                .collect();
            let cur_name = transferring
                .first()
                .and_then(|t| t.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let cur_base = Path::new(cur_name)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let speed = stats_speed(&stats);

            let changed = {
                let mut st = self.state.lock().unwrap();
                if let Some(f) = st.folders.get_mut(fid) {
                    f.moving = moving;
                    let mut progress = Map::new();
                    progress.insert(
                        "bytes".into(),
                        Value::from(stats.get("bytes").and_then(Value::as_i64).unwrap_or(0)),
                    );
                    progress.insert(
                        "totalBytes".into(),
                        Value::from(stats.get("totalBytes").and_then(Value::as_i64).unwrap_or(0)),
                    );
                    progress.insert(
                        "transfers".into(),
                        Value::from(stats.get("transfers").and_then(Value::as_i64).unwrap_or(0)),
                    );
                    progress.insert(
                        "totalTransfers".into(),
                        Value::from(
                            stats
                                .get("totalTransfers")
                                .and_then(Value::as_i64)
                                .unwrap_or(0),
                        ),
                    );
                    progress.insert(
                        "checks".into(),
                        Value::from(stats.get("checks").and_then(Value::as_i64).unwrap_or(0)),
                    );
                    progress.insert("expectedChecks".into(), Value::from(f.expected_checks));
                    progress.insert(
                        "current".into(),
                        Value::String(util::neutralize_controls(&cur_base, false)),
                    );
                    progress.insert("speed".into(), Value::from(speed));
                    if progress != f.progress {
                        f.progress = progress;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if changed {
                self.mark();
            }
            return;
        }

        self.finish_sync(fid, js).await;
    }

    async fn finish_sync(self: &Arc<Self>, fid: &str, js: Value) {
        let mut changes = 0i64;
        let mut checks = 0i64;
        if let Ok(stats) = self
            .rc_worker(
                fid,
                "core/stats",
                json!({ "group": SYNC_STATS_GROUP, "short": true }),
                5.0,
            )
            .await
        {
            changes = stats.get("transfers").and_then(Value::as_i64).unwrap_or(0)
                + stats.get("deletes").and_then(Value::as_i64).unwrap_or(0)
                + stats.get("renames").and_then(Value::as_i64).unwrap_or(0);
            checks = stats.get("checks").and_then(Value::as_i64).unwrap_or(0);
        }

        self.stop_worker(fid).await;

        let text = js
            .get("output")
            .and_then(Value::as_object)
            .and_then(|o| o.get("output"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let err = js
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let success = js.get("success").and_then(Value::as_bool).unwrap_or(false);
        let now = util::now_unix();
        let conflicts = parse_conflicts(&text);

        if !conflicts.is_empty() {
            let count = conflicts.len();
            self.notify(
                &format!("conflict:{fid}"),
                "Sync conflict",
                &format!(
                    "Kept both versions of {}. Open {} to see which.",
                    if count > 1 {
                        format!("{count} files")
                    } else {
                        "a file".to_string()
                    },
                    paths::APP_NAME
                ),
                "normal",
            );
        }

        let mut attention_notify: Option<(String, String)> = None;
        let was_resync;

        {
            let mut st = self.state.lock().unwrap();
            let Some(f) = st.folders.get(fid) else {
                return;
            };
            was_resync = f.run_resync;
            let user_filters_path = Self::filters_of_locked(&st, f)
                .0
                .to_string_lossy()
                .into_owned();
            let compiled_path = paths::rclone_filters_file(fid)
                .to_string_lossy()
                .into_owned();
            let sync_interval = st.cfg.sync_interval_min;
            let online = st.online;

            let f = st.folders.get_mut(fid).unwrap();
            f.moving.clear();
            let rerun = std::mem::replace(&mut f.rerun, false);
            let run_cursor = f.next_cursor.take();
            f.job_id = 0;
            f.progress.clear();

            if !conflicts.is_empty() {
                let mut merged = conflicts.clone();
                for existing in &f.conflicts {
                    if !merged.contains(existing) {
                        merged.push(existing.clone());
                    }
                }
                merged.truncate(20);
                f.conflicts = merged;
            }

            if success {
                f.initialized = true;
                f.resync_reason.clear();
                if !was_resync {
                    f.recovery_attempted = false;
                }
                f.filters_md5 = f.run_filters_md5.clone();
                f.last_sync = now;
                f.full_sync_at = now;
                f.last_changes = changes;
                f.cursor = run_cursor;
                if checks > 0 {
                    f.expected_checks = checks;
                }
                f.error.clear();
                f.error_kind.clear();
                f.attention.clear();
                f.attention_code.clear();
                f.backoff = 0.0;
                f.next_due = if rerun {
                    now
                } else {
                    now + (sync_interval as f64) * 60.0
                };
                if f.dirty_during_run {
                    f.dirty_since = now;
                    f.last_event = now + FOLLOWUP_DEBOUNCE - DEBOUNCE;
                    f.followup_only = true;
                }
                if rerun {
                    f.asked_for = true;
                    Self::skip_settling(f);
                }
                Self::check_filters_locked(&mut st, fid);
                log_info!(
                    "sync {fid} done: {changes} change(s){}",
                    if conflicts.is_empty() {
                        String::new()
                    } else {
                        format!(" [{} conflict(s)]", conflicts.len())
                    }
                );
            } else {
                let run_info = Run {
                    remote: f.remote.clone(),
                    path: f.path.clone(),
                    initialized: f.initialized,
                    resync_reason: f.resync_reason.clone(),
                    was_resync,
                    recovery_attempted: f.recovery_attempted,
                };
                let diag = sync_failure::diagnose(
                    &err.replace(&compiled_path, &user_filters_path),
                    &text.replace(&compiled_path, &user_filters_path),
                    &run_info,
                );
                let extra = if !diag.transient.is_empty() {
                    format!(" ({})", diag.transient)
                } else if diag.changed.is_some() {
                    " (a file changed while it was copied)".to_string()
                } else {
                    String::new()
                };
                log_warn!("sync {fid} failed: {}{extra}", diag.detail);

                let note = Self::shared_client_note_of(&st, &run_info.remote);
                let f = st.folders.get_mut(fid).unwrap();
                match diag.action {
                    Action::Attention => {
                        f.attention = diag.message.clone();
                        f.attention_code = diag.code.clone();
                        if diag.repair_after && f.resync_reason.is_empty() {
                            f.resync_reason = "recover".to_string();
                        }
                        attention_notify = Some((diag.code, diag.message));
                    }
                    Action::Lock => {
                        f.retry_at = now + 90.0;
                        f.error = diag.message;
                        f.error_kind = "lock".to_string();
                    }
                    Action::Changed => {
                        Self::retry_once_settled_folder(
                            f,
                            diag.changed.as_deref().unwrap_or(""),
                            was_resync,
                            &text,
                            now,
                        );
                    }
                    Action::Repair => {
                        f.resync_reason = "recover".to_string();
                        f.retry_at = now + 2.0;
                        f.error.clear();
                        f.error_kind.clear();
                    }
                    Action::Retry => {
                        Self::retry_later_folder(f, &diag, was_resync, &text, now, online, &note);
                    }
                }
                if f.retry_at > now {
                    f.next_due = f.next_due.min(f.retry_at);
                }
                Self::keep_changes_waiting_folder(f);
            }
            Self::persist_folder_locked(&mut st, fid);
        }

        if success {
            self.ensure_watching(fid);
        }
        if let Some((code, _)) = attention_notify {
            self.notify(
                &format!("attention:{fid}:{code}"),
                "A synced folder needs attention",
                &format!("Open {} for details.", paths::APP_NAME),
                "critical",
            );
        }
        if changes > 0 || was_resync || !success {
            self.recent_changed(&format!("folder:{fid}"), 1.0);
            self.state.lock().unwrap().backups_stale = true;
        }
        self.mark();
        self.wake_scheduler();
    }

    fn retry_once_settled_folder(
        f: &mut Folder,
        changed: &str,
        was_resync: bool,
        output: &str,
        now: f64,
    ) {
        if !was_resync {
            Self::record_stopped_sync_folder(f, output);
        }
        let streak = matches!(f.error_kind.as_str(), "busy" | "changing");
        let stuck = streak && f.backoff >= CHANGED_MAX_BACKOFF;
        f.force_next = f.force_next || (f.run_forced && !streak);
        f.backoff = if streak {
            (f.backoff * 2.0).max(CHANGED_RETRY).min(CHANGED_MAX_BACKOFF)
        } else {
            CHANGED_RETRY
        };
        f.retry_at = now + f.backoff;
        let name = if changed.is_empty() {
            String::new()
        } else {
            format!(" ({})", util::neutralize_controls(changed, false))
        };
        if stuck {
            f.error = format!(
                "A file never matches its copy in the cloud{name}: it keeps changing, or the cloud changes it on upload. Retrying every 5 minutes."
            );
            f.error_kind = "changing".to_string();
        } else if streak {
            f.error = format!(
                "A file keeps changing while it syncs{name}. Trying again once it settles."
            );
            f.error_kind = "busy".to_string();
        } else {
            f.error.clear();
            f.error_kind = "busy".to_string();
        }
    }

    fn retry_later_folder(
        f: &mut Folder,
        d: &Diagnosis,
        was_resync: bool,
        output: &str,
        now: f64,
        online: bool,
        shared_note: &str,
    ) {
        if !was_resync {
            Self::record_stopped_sync_folder(f, output);
        }
        if matches!(f.error_kind.as_str(), "busy" | "changing") {
            f.backoff = 0.0;
        }
        let mut detail = d.detail.clone();
        if d.kind == "rate" {
            f.backoff = (f.backoff * 2.0).max(120.0).min(1800.0);
            if !shared_note.is_empty() {
                detail = shared_note.to_string();
            }
        } else if d.kind == "network" {
            f.backoff = if online {
                (f.backoff * 2.0).max(30.0).min(NETWORK_MAX_BACKOFF)
            } else {
                NETWORK_MAX_BACKOFF
            };
        } else if d.quick {
            f.backoff = 30.0;
        } else {
            f.backoff = (f.backoff * 2.0).max(60.0).min(1800.0);
        }
        f.retry_at = now + f.backoff;
        f.error = detail;
        f.error_kind = d.kind.clone();
    }

    fn record_stopped_sync_folder(f: &Folder, output: &str) {
        let workdir = paths::bisync_dir(&f.id);
        if bisync::restore_listings(&workdir) {
            log_info!(
                "sync {}: the next one carries on from where it began",
                f.id
            );
        }
        let copied = bisync::record_copies(&workdir, output);
        if !copied.is_empty() {
            log_info!(
                "sync {}: recorded {} file(s) it had copied",
                f.id,
                copied.len()
            );
        }
    }

    pub fn keep_changes_waiting_folder(f: &mut Folder) {
        if !(f.run_had_changes || f.dirty_during_run) {
            return;
        }
        let now = util::now_unix();
        if f.dirty_since == 0.0 {
            f.dirty_since = now;
        }
        f.last_event = now;
        f.followup_only = !f.run_had_changes;
        f.run_had_changes = false;
    }

    pub fn folder_attention(&self, fid: &str, code: &str, message: &str) {
        {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.attention = message.to_string();
                f.attention_code = code.to_string();
            }
            Self::persist_folder_locked(&mut st, fid);
        }
        self.notify(
            &format!("attention:{fid}:{code}"),
            "A synced folder needs attention",
            &format!("Open {} for details.", paths::APP_NAME),
            "critical",
        );
        self.mark();
    }
}
