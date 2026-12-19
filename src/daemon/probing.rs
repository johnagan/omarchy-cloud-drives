//! Timed checks skipped when nothing changed: cloud change feed + inotify.

use crate::cloud_api::CloudError;
use crate::cloud_changes::{self, Account};
use crate::daemon::fsops;
use crate::daemon::types::{Cursor, Folder};
use crate::daemon::{Daemon, DaemonState};
use crate::drive_changes::FolderIds;
use crate::{log_debug, log_info, util};
use std::sync::Arc;
use std::time::Duration;

pub const FULL_CHECK_MAX: f64 = 6.0 * 3600.0;
pub const CLOUD_TIMEOUT: f64 = 10.0;
pub const PROBE_READING: f64 = 5.0;
pub const LIST_TIMEOUT: f64 = 60.0;
pub const MAX_LISTINGS: usize = 2;

impl Daemon {
    fn cloud_account_locked(st: &mut DaemonState, remote: &str) -> Option<Arc<Account>> {
        let rtype = st.remotes.get(remote)?.rtype.as_str();
        if !cloud_changes::is_supported_kind(rtype) || st.rclone_config_path.is_empty() {
            return None;
        }
        let conf_path = st.rclone_config_path.clone();
        let need_new = st
            .cloud_accounts
            .get(remote)
            .is_none_or(|a| a.conf_path != conf_path);
        if need_new {
            let acct = Arc::new(Account::new(conf_path, remote.to_string()));
            st.cloud_accounts.insert(remote.to_string(), acct);
        }
        let acct = Arc::clone(st.cloud_accounts.get(remote)?);
        if acct.supported() {
            Some(acct)
        } else {
            None
        }
    }

    pub fn may_skip_of(st: &DaemonState, f: &Folder, now: f64) -> bool {
        let Some(ref c) = f.cursor else {
            return false;
        };
        !c.value.is_empty()
            && f.watched_since > 0.0
            && f.watched_since <= c.at
            && f.modify_since > 0.0
            && f.modify_since <= c.at
            && f.initialized
            && !Self::sync_held_of(st, f)
            && f.resync_reason.is_empty()
            && !f.force_next
            && f.dirty_since == 0.0
            && !f.dirty_during_run
            && f.job_id == 0
            && f.error.is_empty()
            && f.attention.is_empty()
            && f.backoff == 0.0
            && f.retry_at <= now
            && (now - f.full_sync_at) >= 0.0
            && (now - f.full_sync_at) < FULL_CHECK_MAX
    }

    pub fn forget_cursor_folder(f: &mut Folder) {
        f.cursor = None;
        f.next_cursor = None;
    }

    fn wants_cursor_folder(f: &Folder) -> bool {
        f.next_cursor.is_none() && f.watched_since > 0.0 && f.backoff == 0.0
    }

    pub fn ask_cloud_first(self: &Arc<Self>, fid: &str, now: f64) -> Option<String> {
        let (kind, acct) = {
            let mut st = self.state.lock().unwrap();
            if !st.online {
                return None;
            }
            let (kind, remote) = {
                let f = st.folders.get(fid)?;
                if f.local_id.is_none() {
                    return None;
                }
                let kind = if Self::may_skip_of(&st, f, now) {
                    "probe"
                } else if Self::wants_cursor_folder(f) {
                    "cursor"
                } else {
                    return None;
                };
                (kind.to_string(), f.remote.clone())
            };
            let acct = Self::cloud_account_locked(&mut st, &remote)?;
            if let Some(f) = st.folders.get_mut(fid) {
                f.asking_cloud = kind.clone();
            }
            (kind, acct)
        };

        let d = Arc::clone(self);
        let fid_owned = fid.to_string();
        tokio::spawn(async move {
            d.ask_cloud(&fid_owned, acct).await;
        });
        Some(kind)
    }

    async fn ask_cloud(self: &Arc<Self>, fid: &str, acct: Arc<Account>) {
        let initial_kind = {
            let st = self.state.lock().unwrap();
            st.folders
                .get(fid)
                .map(|f| f.asking_cloud.clone())
                .unwrap_or_default()
        };

        let skipped = if initial_kind == "probe" {
            self.run_probe(fid, &acct).await
        } else {
            false
        };

        if !skipped {
            let take_path = {
                let mut st = self.state.lock().unwrap();
                let eligible = st.online
                    && st.folders.get(fid).is_some_and(|f| {
                        !Self::sync_held_of(&st, f) && Self::wants_cursor_folder(f)
                    });
                if eligible {
                    let f = st.folders.get_mut(fid).unwrap();
                    f.asking_cloud = "cursor".to_string();
                    Some(f.path.clone())
                } else {
                    None
                }
            };

            if let Some(rpath) = take_path {
                self.watch_modify(fid, true);
                let at = util::monotonic_secs();
                let took = {
                    let _permit = self.cloud_slots.acquire().await.ok();
                    tokio::time::timeout(
                        Duration::from_secs_f64(CLOUD_TIMEOUT),
                        acct.take(&rpath),
                    )
                    .await
                };
                let cursor_val = match took {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => {
                        log_info!(
                            "sync {fid}: could not note where the cloud stands ({}); its next check is in full",
                            e.message
                        );
                        String::new()
                    }
                    Err(_) => {
                        log_info!(
                            "sync {fid}: could not note where the cloud stands (no answer in {CLOUD_TIMEOUT:.0} s); its next check is in full"
                        );
                        String::new()
                    }
                };

                let cursor = Cursor {
                    value: cursor_val.clone(),
                    at,
                    ids: None,
                };
                let should_list = {
                    let mut st = self.state.lock().unwrap();
                    let will = !cursor_val.is_empty() && Self::will_list_locked(&st, fid);
                    if let Some(f) = st.folders.get_mut(fid) {
                        f.next_cursor = Some(cursor.clone());
                        if will {
                            f.asking_cloud = "list".to_string();
                        }
                    }
                    will
                };

                if should_list {
                    let ids = self.list_drive_ids(fid, &rpath, &cursor.value, &acct).await;
                    let mut st = self.state.lock().unwrap();
                    if let Some(f) = st.folders.get_mut(fid) {
                        if let Some(ref mut nc) = f.next_cursor {
                            nc.ids = ids;
                        } else {
                            f.next_cursor = Some(Cursor {
                                value: String::new(),
                                at,
                                ids: None,
                            });
                        }
                    }
                }
            }
        }

        {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.asking_cloud.clear();
            }
        }
        self.wake_scheduler();
    }

    fn will_list_locked(st: &DaemonState, fid: &str) -> bool {
        let Some(f) = st.folders.get(fid) else {
            return false;
        };
        let is_drive = st
            .remotes
            .get(&f.remote)
            .is_some_and(|r| r.rtype == "drive");
        let listing_count = st
            .folders
            .values()
            .filter(|g| g.asking_cloud == "list")
            .count();
        is_drive
            && f.initialized
            && f.dirty_since == 0.0
            && !f.asked_for
            && f.resync_reason.is_empty()
            && !f.force_next
            && f.list_again_at <= util::now_unix()
            && listing_count < MAX_LISTINGS
    }

    async fn list_drive_ids(
        self: &Arc<Self>,
        fid: &str,
        rpath: &str,
        cursor_val: &str,
        acct: &Arc<Account>,
    ) -> Option<Arc<FolderIds>> {
        let started = util::monotonic_secs();
        let deadline = started + LIST_TIMEOUT;

        let unwanted = || {
            let st = self.state.lock().unwrap();
            match st.folders.get(fid) {
                None => true,
                Some(f) => {
                    f.dirty_since > 0.0
                        || f.next_cursor.as_ref().map(|c| c.value.as_str()) != Some(cursor_val)
                        || Self::sync_held_of(&st, f)
                }
            }
        };
        let give_up = || unwanted() || util::monotonic_secs() > deadline;

        let res = tokio::time::timeout(
            Duration::from_secs_f64(LIST_TIMEOUT),
            acct.folder_ids(rpath, &give_up),
        )
        .await;

        match res {
            Ok(Ok(ids)) => {
                if unwanted() {
                    return None;
                }
                if ids.is_none() {
                    let mut st = self.state.lock().unwrap();
                    if let Some(f) = st.folders.get_mut(fid) {
                        f.list_again_at = util::now_unix() + FULL_CHECK_MAX;
                    }
                }
                log_debug!(
                    "sync {fid}: Drive items listed in {:.1} s: {}",
                    util::monotonic_secs() - started,
                    ids.as_ref()
                        .map(|i| i.inside.len().to_string())
                        .unwrap_or_else(|| "of no use (shortcut, name not unique)".to_string())
                );
                ids.map(Arc::new)
            }
            Ok(Err(e)) => {
                if !unwanted() {
                    let too_long = util::monotonic_secs() > deadline;
                    log_info!(
                        "sync {fid}: could not list its items in Drive ({}); its next check runs if anything in the Drive changed{}",
                        reason_cloud(&e),
                        if too_long { ", and it isn't listed again for 6 h" } else { "" }
                    );
                    if too_long {
                        let mut st = self.state.lock().unwrap();
                        if let Some(f) = st.folders.get_mut(fid) {
                            f.list_again_at = util::now_unix() + FULL_CHECK_MAX;
                        }
                    }
                }
                None
            }
            Err(_) => {
                if !unwanted() {
                    log_info!(
                        "sync {fid}: could not list its items in Drive (no answer in {LIST_TIMEOUT:.0} s); its next check runs if anything in the Drive changed, and it isn't listed again for 6 h"
                    );
                    let mut st = self.state.lock().unwrap();
                    if let Some(f) = st.folders.get_mut(fid) {
                        f.list_again_at = util::now_unix() + FULL_CHECK_MAX;
                    }
                }
                None
            }
        }
    }

    async fn run_probe(self: &Arc<Self>, fid: &str, acct: &Arc<Account>) -> bool {
        let cursor = {
            let st = self.state.lock().unwrap();
            st.folders.get(fid).and_then(|f| f.cursor.clone())
        };
        let Some(cursor) = cursor else {
            return false;
        };
        if !self.inotify_sees_all(fid).await {
            return false;
        }
        let started = util::monotonic_secs();
        let give_up = || util::monotonic_secs() - started > PROBE_READING;
        let probed = {
            let _permit = self.cloud_slots.acquire().await.ok();
            tokio::time::timeout(
                Duration::from_secs_f64(CLOUD_TIMEOUT),
                acct.probe(&cursor.value, cursor.ids.as_deref(), Some(&give_up)),
            )
            .await
        };

        let new_val = match probed {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => {
                log_info!(
                    "sync {fid}: the cloud could not say what changed ({}); checking in full",
                    reason_cloud(&e)
                );
                let mut st = self.state.lock().unwrap();
                if let Some(f) = st.folders.get_mut(fid)
                    && f.next_cursor.is_none()
                {
                    f.next_cursor = Some(Cursor {
                        value: String::new(),
                        at: util::monotonic_secs(),
                        ids: None,
                    });
                }
                None
            }
            Err(_) => {
                log_info!(
                    "sync {fid}: the cloud could not say what changed (no answer in {CLOUD_TIMEOUT:.0} s); checking in full"
                );
                let mut st = self.state.lock().unwrap();
                if let Some(f) = st.folders.get_mut(fid)
                    && f.next_cursor.is_none()
                {
                    f.next_cursor = Some(Cursor {
                        value: String::new(),
                        at: util::monotonic_secs(),
                        ids: None,
                    });
                }
                None
            }
        };

        {
            let mut st = self.state.lock().unwrap();
            let Some(f) = st.folders.get_mut(fid) else {
                return false;
            };
            if f.cursor.as_ref().map(|c| c.value.as_str()) != Some(cursor.value.as_str()) {
                return false;
            }
            match new_val {
                Some(nv) if !nv.is_empty() => {
                    f.cursor = Some(Cursor {
                        value: nv,
                        at: cursor.at,
                        ids: cursor.ids.clone(),
                    });
                }
                _ => {
                    f.cursor = None;
                    return false;
                }
            }
        }

        if !self.inotify_sees_all(fid).await {
            return false;
        }

        let now = util::now_unix();
        let skipped = {
            let mut st = self.state.lock().unwrap();
            let interval = st.cfg.sync_interval_min;
            let ok = st
                .folders
                .get(fid)
                .is_some_and(|f| Self::may_skip_of(&st, f, now));
            if ok && let Some(f) = st.folders.get_mut(fid) {
                f.next_due = now + (interval as f64) * 60.0;
                f.last_sync = now;
                f.last_changes = 0;
                true
            } else {
                false
            }
        };
        if skipped {
            log_info!("sync {fid}: no changes in the cloud or on this device, check skipped");
            self.mark();
        }
        skipped
    }

    async fn inotify_sees_all(self: &Arc<Self>, fid: &str) -> bool {
        let info = {
            let st = self.state.lock().unwrap();
            st.folders
                .get(fid)
                .and_then(|f| f.local_id.map(|id| (f.local.clone(), id)))
        };
        if let Some((local, lid)) = info {
            match self.fs(move || fsops::watches_see_all(&local, lid), 2.0).await {
                Ok(true) => return true,
                Err(_) => {
                    let mut st = self.state.lock().unwrap();
                    if let Some(f) = st.folders.get_mut(fid) {
                        f.cursor = None;
                    }
                    return false;
                }
                Ok(false) => {}
            }
        }
        {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.cursor = None;
            }
        }
        self.unwatch_folder(fid);
        self.watch_folder(fid);
        false
    }
}

fn reason_cloud(e: &CloudError) -> &str {
    &e.message
}
