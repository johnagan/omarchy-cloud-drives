//! Building the JSON state pushed to connected clients (bar widget & CLI).

use crate::daemon::types::{Drive, Folder, WAITING_KINDS};
use crate::daemon::{Daemon, DaemonState};
use crate::{filters, paths, providers, util};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

impl Daemon {
    pub fn folder_default_name_of(st: &DaemonState, f: &Folder) -> String {
        if !f.path.is_empty() {
            return Path::new(&f.path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| f.path.clone());
        }
        st.cfg
            .remotes
            .get(&f.remote)
            .and_then(|c| c.label.clone())
            .unwrap_or_else(|| f.remote.clone())
    }

    pub fn folder_state_json(st: &DaemonState, f: &Folder, now: f64) -> Value {
        let state = if f.job_id != 0 {
            "syncing"
        } else if f.paused {
            "paused"
        } else if st.cfg.work_offline {
            "offline"
        } else if !f.attention.is_empty() {
            "attention"
        } else if !f.error.is_empty() && WAITING_KINDS.contains(&f.error_kind.as_str()) {
            "waiting"
        } else if !f.error.is_empty() && f.retry_at > now {
            "error"
        } else if !f.initialized || !f.resync_reason.is_empty() {
            "pending"
        } else if f.dirty_since > 0.0 && !f.followup_only {
            "changes"
        } else {
            "synced"
        };

        let default_name = Self::folder_default_name_of(st, f);
        let name = if f.label.is_empty() {
            default_name.clone()
        } else {
            f.label.clone()
        };
        let next_sync = if f.job_id == 0 {
            f.next_due.max(f.retry_at) as i64
        } else {
            0
        };
        let resync = if f.job_id != 0 {
            f.run_resync
        } else {
            !f.resync_reason.is_empty() || !f.initialized
        };
        let conflicts_preview: Vec<&String> = f.conflicts.iter().take(5).collect();

        json!({
            "id": f.id,
            "remote": f.remote,
            "path": f.path,
            "name": name,
            "label": f.label,
            "defaultName": default_name,
            "local": f.local,
            "state": state,
            "paused": f.paused,
            "localChanges": f.dirty_since > 0.0 && !f.followup_only,
            "initialized": f.initialized,
            "lastSync": f.last_sync as i64,
            "lastChanges": f.last_changes,
            "nextSync": next_sync,
            "error": f.error,
            "errorKind": f.error_kind,
            "attention": f.attention,
            "attentionCode": f.attention_code,
            "resync": resync,
            "progress": f.progress,
            "conflicts": conflicts_preview,
            "conflictCount": f.conflicts.len(),
            "watching": f.watching,
            "watchError": f.watch_error,
            "excludes": f.excludes,
        })
    }

    pub fn build_state_locked(st: &DaemonState) -> Value {
        let now = util::now_unix();
        let mut names: Vec<&String> = st.remotes.keys().collect();
        names.sort_by_key(|n| {
            let enabled = st.cfg.remotes.get(*n).is_some_and(|c| c.is_enabled());
            let active = enabled
                || st
                    .drives
                    .get(*n)
                    .is_some_and(|d| d.mount_state == "mounted" || d.mount_state == "mounting");
            (!active, n.to_lowercase())
        });

        let mut drives_json = Vec::with_capacity(names.len());
        let mut folder_count = 0usize;
        let mut syncing = 0usize;
        let mut attention = 0usize;
        let mut uploads = 0i64;
        let mut mounted = 0usize;
        let mut streaming = 0usize;
        let mut waiting_network = 0usize;
        let mut local_changes = 0usize;

        for name in names {
            let r = &st.remotes[name];
            let c = st.cfg.remotes.get(name);
            let default_drive = Drive::new(name.clone());
            let d = st.drives.get(name).unwrap_or(&default_drive);
            let prov = &r.provider;
            let q = st.st.quota.get(name);
            let total = q.map(|q| q.total).unwrap_or(0);
            let used = q.map(|q| q.used).unwrap_or(0);
            let free = q.map(|q| q.free).unwrap_or(0);

            let mut matching_folders: Vec<&Folder> = st
                .folders
                .values()
                .filter(|f| f.remote == *name)
                .collect();
            matching_folders.sort_by_key(|f| f.path.to_lowercase());

            let folders_json: Vec<Value> = matching_folders
                .iter()
                .map(|f| Self::folder_state_json(st, f, now))
                .collect();

            folder_count += folders_json.len();
            for fj in &folders_json {
                let fstate = fj["state"].as_str().unwrap_or("");
                if fstate == "syncing" {
                    syncing += 1;
                }
                if fstate == "waiting" && fj["errorKind"].as_str() == Some("network") {
                    waiting_network += 1;
                }
                if fj["localChanges"].as_bool() == Some(true) {
                    local_changes += 1;
                }
                if !fj["attention"].as_str().unwrap_or("").is_empty()
                    || fstate == "error"
                    || fj["conflictCount"].as_u64().unwrap_or(0) > 0
                {
                    attention += 1;
                }
            }
            if matches!(d.mount_state.as_str(), "error" | "foreign") {
                attention += 1;
            }
            uploads += d.uploads;
            if d.mount_state == "mounted" {
                mounted += 1;
            }
            let sync_mode = c.is_some_and(|rc| rc.is_sync());
            let enabled = c.is_some_and(|rc| rc.is_enabled());
            let stream_on = !sync_mode && enabled;
            if stream_on {
                streaming += 1;
            }

            let mount_state = if d.mount_state == "off" && stream_on && st.cfg.work_offline {
                "offline"
            } else {
                d.mount_state.as_str()
            };
            let hidden = c.map(|rc| rc.hidden_hints.as_slice()).unwrap_or(&[]);
            let quota_pct = if total > 0 {
                ((used as f64 / total as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            let mode = if sync_mode { "sync" } else { "stream" };
            let folder_mode = c.map(|rc| rc.folder_mode()).unwrap_or("all");
            let folder_selection = c.map(|rc| rc.folder_selection.clone()).unwrap_or_default();

            drives_json.push(json!({
                "name": name,
                "label": c.and_then(|rc| rc.label.as_deref()).unwrap_or(name),
                "type": r.rtype,
                "provider": prov.name,
                "providerId": prov.id,
                "glyph": prov.glyph,
                "color": prov.color,
                "mode": mode,
                "sync": sync_mode,
                "enabled": enabled,
                "stream": stream_on,
                "folderMode": folder_mode,
                "folderSelection": folder_selection,
                "mountState": mount_state,
                "mounted": d.mount_state == "mounted",
                "mountPath": Self::desired_mount_point_of(st, name).to_string_lossy(),
                "customPath": c.and_then(|rc| rc.mount_path.as_ref()).is_some(),
                "error": d.error,
                "errorKind": d.error_kind,
                "retrying": now < d.retry_at && d.retry_at.is_finite(),
                "quotaKnown": total > 0,
                "quotaTotal": total,
                "quotaUsed": used,
                "quotaFree": free,
                "quotaPercent": quota_pct,
                "uploads": d.uploads,
                "cacheBytes": d.cache_bytes,
                "warnings": providers::visible_warnings(&r.warnings, hidden),
                "customClient": r.custom_client,
                "canCustomClient": providers::has_client_guide(&r.rtype),
                "folders": folders_json,
            }));
        }

        let recent_json: Vec<Value> = st.recent.iter().map(crate::recent::RecentFile::to_json).collect();

        json!({
            "version": paths::VERSION,
            "engine": {
                "state": st.engine_state,
                "error": st.engine_error,
                "version": st.rclone_version,
            },
            "online": st.online,
            "mountRoot": Self::cloud_root_of(st).to_string_lossy(),
            "localRoot": Self::cloud_root_of(st).to_string_lossy(),
            "cloudRoot": Self::cloud_root_of(st).to_string_lossy(),
            "settings": st.cfg.settings_json(),
            "drives": drives_json,
            "summary": {
                "drives": drives_json.len(),
                "streaming": streaming,
                "mounted": mounted,
                "folders": folder_count,
                "syncing": syncing,
                "waitingNetwork": waiting_network,
                "localChanges": local_changes,
                "attention": attention,
                "uploads": uploads,
            },
            "transfers": {
                "count": st.transfers.count,
                "speed": st.transfers.speed,
                "names": st.transfers.names,
            },
            "recent": recent_json,
            "auth": {
                "busy": st.auth.busy,
                "waiting": st.auth.waiting,
                "url": st.auth.url,
                "promptState": st.auth.prompt_state,
                "promptHelp": st.auth.prompt_help,
                "error": st.auth.error,
                "success": st.auth.success,
                "remote": st.auth.remote,
            },
            "paths": {
                "log": paths::daemon_log().to_string_lossy(),
                "rcloneLog": paths::rclone_log().to_string_lossy(),
                "filters": paths::filters_file().to_string_lossy(),
                "config": paths::config_file().to_string_lossy(),
                "backups": paths::backup_root().to_string_lossy(),
            },
            "backupFiles": st.backup_files,
            "filters": {
                "excludes": filters::excludes_of(&st.global_filters),
                "otherRules": filters::other_rules(&st.global_filters),
            },
        })
    }

    pub fn state_line(&self) -> String {
        let st = self.state.lock().unwrap();
        serde_json::to_string(&json!({
            "type": "state",
            "data": Self::build_state_locked(&st),
        }))
        .unwrap_or_else(|_| "{}".to_string())
    }

    pub async fn broadcaster(&self) {
        while !self.is_stopping() {
            tokio::select! {
                _ = self.dirty.notified() => {}
                _ = self.stop.notified() => return,
            }
            // Coalesce bursts of changes into one state push
            tokio::time::sleep(Duration::from_millis(80)).await;
            if self.is_stopping() {
                return;
            }
            let (line, clients) = {
                let mut st = self.state.lock().unwrap();
                if st.clients.is_empty() {
                    continue;
                }
                let line = serde_json::to_string(&json!({
                    "type": "state",
                    "data": Self::build_state_locked(&st),
                }))
                .unwrap_or_else(|_| "{}".to_string());
                if line == st.last_state_line {
                    continue;
                }
                st.last_state_line = line.clone();
                let clients: Vec<(u64, crate::daemon::types::ClientTx)> =
                    st.clients.iter().map(|(&id, tx)| (id, tx.clone())).collect();
                (line, clients)
            };

            let mut dropped = Vec::new();
            for (id, tx) in clients {
                if tx.try_send(line.clone()).is_err() {
                    dropped.push(id);
                }
            }
            if !dropped.is_empty() {
                let mut st = self.state.lock().unwrap();
                for id in dropped {
                    st.clients.remove(&id);
                }
            }
        }
    }
}
