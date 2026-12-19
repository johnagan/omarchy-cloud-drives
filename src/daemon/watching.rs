//! Local changes via Linux inotify wake the syncer immediately.

use crate::daemon::fsops;
use crate::daemon::types::{MAX_WATCH_DIRS, is_ignored_event_name};
use crate::daemon::{Daemon, DaemonState};
use crate::inotify::{
    IN_CREATE, IN_DELETE_SELF, IN_IGNORED, IN_ISDIR, IN_MODIFY, IN_MOVE_SELF, IN_MOVED_TO,
    IN_Q_OVERFLOW, IN_UNMOUNT, Inotify, WATCH_MASK,
};
use crate::{log_warn, util};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tokio::io::unix::AsyncFd;

const WATCH_RETRY: f64 = 3600.0;

impl Daemon {
    pub fn init_inotify(self: &Arc<Self>) {
        match Inotify::new() {
            Ok(ino) => {
                let ino = Arc::new(ino);
                *self.inotify.lock().unwrap() = Some(Arc::clone(&ino));
                let d = Arc::clone(self);
                tokio::spawn(async move {
                    // Safety: `ino` owns the inotify fd via `OwnedFd` inside `Arc<Inotify>`
                    // and stays alive for the full lifetime of `afd`.
                    let Ok(afd) = (unsafe { AsyncFd::register(ino) }) else {
                        return;
                    };
                    loop {
                        tokio::select! {
                            res = afd.readable() => {
                                match res {
                                    Ok(mut guard) => {
                                        d.on_inotify();
                                        guard.clear_ready();
                                    }
                                    Err(_) => break,
                                }
                            }
                            _ = d.stop.notified() => break,
                        }
                    }
                });
            }
            Err(e) => {
                log_warn!("inotify unavailable ({e}); folders kept local sync on a timer only");
            }
        }
    }

    pub fn watch_folder(self: &Arc<Self>, fid: &str) {
        let local = {
            let mut st = self.state.lock().unwrap();
            let Some(f) = st.folders.get_mut(fid) else {
                return;
            };
            f.watch_complete = true;
            f.local.clone()
        };
        self.watch_tree(fid, &local);
    }

    pub fn watch_tree(self: &Arc<Self>, fid: &str, top: &str) {
        {
            let mut st = self.state.lock().unwrap();
            let Some(f) = st.folders.get_mut(fid) else {
                return;
            };
            f.watch_pending += 1;
            Self::update_watched_since_folder(f);
        }
        let d = Arc::clone(self);
        let fid_owned = fid.to_string();
        let top_owned = top.to_string();
        tokio::spawn(async move {
            d.add_watches(&fid_owned, &top_owned).await;
        });
    }

    pub fn ensure_watching(self: &Arc<Self>, fid: &str) {
        let action = {
            let st = self.state.lock().unwrap();
            let Some(f) = st.folders.get(fid) else {
                return;
            };
            if !f.watch_error.is_empty() || f.watch_pending > 0 {
                0
            } else if !f.watching {
                1 // unwatch + watch
            } else if !f.watch_complete && util::now_unix() >= f.watch_retry_at {
                2 // watch
            } else {
                0
            }
        };
        if action == 1 {
            self.unwatch_folder(fid);
            self.watch_folder(fid);
        } else if action == 2 {
            self.watch_folder(fid);
        }
    }

    fn update_watched_since_folder(f: &mut crate::daemon::types::Folder) {
        if !(f.watching && f.watch_complete && f.watch_pending == 0) {
            f.watched_since = 0.0;
        } else if f.watched_since == 0.0 {
            f.watched_since = util::monotonic_secs();
        }
    }

    async fn add_watches(self: &Arc<Self>, fid: &str, top: &str) {
        let complete = self.watch_dirs(fid, top).await;
        let mut st = self.state.lock().unwrap();
        if let Some(f) = st.folders.get_mut(fid) {
            f.watch_pending = (f.watch_pending - 1).max(0);
            if !complete {
                f.watch_complete = false;
                if top == f.local {
                    f.watch_retry_at = util::now_unix() + WATCH_RETRY;
                }
            }
            Self::update_watched_since_folder(f);
        }
    }

    async fn watch_dirs(&self, fid: &str, top: &str) -> bool {
        let ino = self.inotify.lock().unwrap().clone();
        let Some(ino) = ino else {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.watch_error =
                    "File watching is unavailable; syncing on a timer only".to_string();
            }
            return false;
        };

        let (local, matcher) = {
            let mut st = self.state.lock().unwrap();
            let Some(local) = st.folders.get(fid).map(|f| f.local.clone()) else {
                return false;
            };
            let m = Self::matcher_for(&mut st, fid);
            (local, m)
        };

        let whole = top == local;
        let top_c = top.to_string();
        let local_c = local.clone();
        let matcher_c = matcher.clone();

        let walk_res = self
            .fs(
                move || {
                    let lid = if whole {
                        fsops::local_id(&top_c)?
                    } else {
                        None
                    };
                    let (dirs, complete) = fsops::collect_dirs(
                        &top_c,
                        MAX_WATCH_DIRS,
                        Some(|d: &str| matcher_c.ignored(&fsops::relative(d, &local_c), true)),
                    );
                    Ok::<_, std::io::Error>((lid, dirs, complete))
                },
                120.0,
            )
            .await;

        let (local_id, mut dirs, mut complete) = match walk_res {
            Ok(Ok(tuple)) => tuple,
            _ => {
                if whole {
                    let mut st = self.state.lock().unwrap();
                    if let Some(f) = st.folders.get_mut(fid) {
                        f.local_id = None;
                    }
                }
                return false;
            }
        };

        if whole {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.folders.get_mut(fid) {
                f.local_id = local_id;
            }
        }

        let mut known: HashSet<String> = dirs.iter().cloned().collect();
        while !dirs.is_empty() {
            let (still_exists, add_ok, has_err) = {
                let mut st = self.state.lock().unwrap();
                if !st.folders.contains_key(fid) {
                    return false;
                }
                let ok = Self::add_dir_watches_locked(&mut st, fid, &ino, &dirs);
                let herr = st
                    .folders
                    .get(fid)
                    .is_some_and(|f| !f.watch_error.is_empty());
                (true, ok, herr)
            };
            if !still_exists {
                return false;
            }
            complete = complete && add_ok;
            if has_err {
                complete = false;
                self.mark();
                break;
            }

            let dirs_c = dirs.clone();
            let known_c = known.clone();
            let local_c2 = local.clone();
            let matcher_c2 = matcher.clone();
            let next_res = self
                .fs(
                    move || {
                        fsops::new_child_dirs(
                            &dirs_c,
                            &known_c,
                            Some(|d: &str| matcher_c2.ignored(&fsops::relative(d, &local_c2), true)),
                        )
                    },
                    120.0,
                )
                .await;
            let (new_dirs, read_ok) = match next_res {
                Ok(pair) => pair,
                Err(_) => {
                    complete = false;
                    break;
                }
            };
            complete = complete && read_ok;
            if known.len() + new_dirs.len() > MAX_WATCH_DIRS {
                complete = false;
                break;
            }
            if !new_dirs.is_empty() {
                for d in &new_dirs {
                    known.insert(d.clone());
                }
                let now = util::now_unix();
                let marked = {
                    let mut st = self.state.lock().unwrap();
                    Self::mark_folder_dirty_locked(&mut st, fid, now)
                };
                if marked {
                    self.mark();
                }
                self.wake_scheduler();
            }
            dirs = new_dirs;
        }

        let changed = {
            let mut st = self.state.lock().unwrap();
            let has_wds = st
                .folder_wds
                .get(fid)
                .is_some_and(|wds| !wds.is_empty());
            if let Some(f) = st.folders.get_mut(fid) {
                let was = f.watching;
                f.watching = has_wds;
                f.watching != was
            } else {
                false
            }
        };
        if changed {
            self.mark();
        }
        complete
    }

    fn add_dir_watches_locked(
        st: &mut DaemonState,
        fid: &str,
        ino: &Inotify,
        dirs: &[String],
    ) -> bool {
        let mod_on = st
            .folders
            .get(fid)
            .is_some_and(|f| f.modify_since > 0.0);
        let mask = WATCH_MASK | if mod_on { IN_MODIFY } else { 0 };
        let mut complete = true;
        for d in dirs {
            match ino.add_watch(d, mask) {
                Ok(wd) => {
                    st.wd.insert(wd, (fid.to_string(), d.clone()));
                    st.folder_wds
                        .entry(fid.to_string())
                        .or_default()
                        .insert(wd);
                }
                Err(e) => {
                    if e.raw_os_error() == Some(libc::ENOSPC) {
                        if let Some(f) = st.folders.get_mut(fid) {
                            f.watch_error = "Too many folders to watch (raise fs.inotify.max_user_watches); syncing on a timer".to_string();
                        }
                        return false;
                    }
                    complete = complete && e.raw_os_error() == Some(libc::ENOENT);
                }
            }
        }
        complete
    }

    pub fn watch_modify(&self, fid: &str, on: bool) {
        let ino = self.inotify.lock().unwrap().clone();
        let mut st = self.state.lock().unwrap();
        let already = st.folders.get(fid).is_some_and(|f| f.modify_since > 0.0);
        if on && already {
            return;
        }
        if let Some(f) = st.folders.get_mut(fid) {
            f.modify_since = 0.0;
        }
        let Some(ino) = ino else { return };

        let wds: Vec<i32> = st
            .folder_wds
            .get(fid)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        let mask = WATCH_MASK | if on { IN_MODIFY } else { 0 };
        let mut every = true;
        for wd in wds {
            let Some((_, path)) = st.wd.get(&wd) else {
                every = false;
                continue;
            };
            match ino.add_watch(path, mask) {
                Ok(new_wd) => {
                    if new_wd != wd {
                        every = false;
                        if !st.wd.contains_key(&new_wd) {
                            let _ = ino.rm_watch(new_wd);
                        }
                    }
                }
                Err(_) => {
                    every = false;
                }
            }
        }
        if on
            && every
            && let Some(f) = st.folders.get_mut(fid)
        {
            f.modify_since = util::monotonic_secs();
        }
    }

    pub fn unwatch_folder(&self, fid: &str) {
        let ino = self.inotify.lock().unwrap().clone();
        let mut st = self.state.lock().unwrap();
        if let Some(f) = st.folders.get_mut(fid) {
            f.watch_complete = false;
            f.modify_since = 0.0;
            Self::update_watched_since_folder(f);
        }
        if let Some(wds) = st.folder_wds.remove(fid) {
            for wd in wds {
                st.wd.remove(&wd);
                if let Some(ref ino) = ino {
                    let _ = ino.rm_watch(wd);
                }
            }
        }
    }

    fn on_inotify(self: &Arc<Self>) {
        let Some(ino) = self.inotify.lock().unwrap().clone() else {
            return;
        };
        let now = util::now_unix();
        let events = match ino.read() {
            Ok(evs) => evs,
            Err(_) => {
                self.events_lost(now);
                return;
            }
        };

        let mut touched: HashSet<String> = HashSet::new();
        let mut quieted: HashSet<String> = HashSet::new();
        let mut to_watch: Vec<(String, String)> = Vec::new();
        let mut need_mark = false;

        {
            let mut st = self.state.lock().unwrap();
            for ev in events {
                if (ev.mask & IN_Q_OVERFLOW) != 0 {
                    Self::events_lost_locked(&mut st, now);
                    need_mark = true;
                    continue;
                }
                let Some((fid, dirpath)) = st.wd.get(&ev.wd).cloned() else {
                    continue;
                };
                if (ev.mask & IN_UNMOUNT) != 0
                    && let Some(f) = st.folders.get_mut(&fid)
                {
                    f.watch_complete = false;
                    Self::update_watched_since_folder(f);
                }
                if (ev.mask & IN_IGNORED) != 0 {
                    st.wd.remove(&ev.wd);
                    if let Some(set) = st.folder_wds.get_mut(&fid) {
                        set.remove(&ev.wd);
                    }
                    continue;
                }
                if !st.folders.contains_key(&fid) {
                    continue;
                }
                if (ev.mask & IN_MODIFY) != 0 {
                    if let Some(f) = st.folders.get_mut(&fid) {
                        f.cursor = None;
                        f.next_cursor = None;
                    }
                    quieted.insert(fid);
                    continue;
                }
                let local = st.folders[&fid].local.clone();
                if !ev.name.is_empty() {
                    let full = Path::new(&dirpath).join(&ev.name);
                    let rel = fsops::relative(&full.to_string_lossy(), &local);
                    let is_dir = (ev.mask & IN_ISDIR) != 0;
                    let matcher = Self::matcher_for(&mut st, &fid);
                    if matcher.ignored(&rel, is_dir) {
                        continue;
                    }
                    if !is_dir && is_ignored_event_name(&ev.name) {
                        if let Some(f) = st.folders.get_mut(&fid) {
                            f.cursor = None;
                            f.next_cursor = None;
                        }
                        continue;
                    }
                    if is_dir && (ev.mask & (IN_CREATE | IN_MOVED_TO)) != 0 {
                        to_watch.push((fid.clone(), full.to_string_lossy().into_owned()));
                    }
                }
                if (ev.mask & (IN_DELETE_SELF | IN_MOVE_SELF)) != 0 && dirpath == local {
                    if let Some(f) = st.folders.get_mut(&fid) {
                        f.watching = false;
                        Self::update_watched_since_folder(f);
                    }
                }
                touched.insert(fid.clone());
                if Self::mark_folder_dirty_locked(&mut st, &fid, now) {
                    need_mark = true;
                }
            }
        }

        for fid in quieted {
            self.watch_modify(&fid, false);
        }
        for (fid, path) in to_watch {
            self.watch_tree(&fid, &path);
        }
        for fid in &touched {
            self.recent_changed(&format!("folder:{fid}"), 2.0);
        }
        if need_mark {
            self.mark();
        }
        if !touched.is_empty() {
            self.wake_scheduler();
        }
    }

    fn events_lost(&self, now: f64) {
        let fids: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            Self::events_lost_locked(&mut st, now);
            st.folders.keys().cloned().collect()
        };
        for fid in fids {
            self.recent_changed(&format!("folder:{fid}"), 2.0);
        }
        self.mark();
        self.wake_scheduler();
    }

    fn events_lost_locked(st: &mut DaemonState, now: f64) {
        let fids: Vec<String> = st.folders.keys().cloned().collect();
        for fid in fids {
            if let Some(f) = st.folders.get_mut(&fid) {
                f.watch_complete = false;
                Self::update_watched_since_folder(f);
            }
            Self::mark_folder_dirty_locked(st, &fid, now);
        }
    }

    pub fn mark_folder_dirty_locked(st: &mut DaemonState, fid: &str, now: f64) -> bool {
        let held = {
            let Some(f) = st.folders.get_mut(fid) else {
                return false;
            };
            if let Some(ref mut nc) = f.next_cursor {
                nc.ids = None;
            }
            if f.job_id != 0 {
                f.dirty_during_run = true;
                return false;
            }
            let first = f.dirty_since == 0.0 || f.followup_only;
            if first {
                f.dirty_since = now;
                f.followup_only = false;
            }
            f.last_event = now;
            if first {
                Some(f.paused || st.cfg.work_offline)
            } else {
                None
            }
        };
        if let Some(is_held) = held {
            if is_held {
                Self::persist_folder_locked(st, fid);
            }
            return true;
        }
        false
    }
}
