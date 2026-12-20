//! Shared daemon types, constants, and small helpers.

use crate::drive_changes::FolderIds;
use crate::providers::{ProviderMeta, Warning};
use crate::rc::{RcClient, RcError};
use crate::util;
use regex::Regex;
use serde_json::{Map, Value};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tokio::process::Child;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

pub const TICK_ACTIVE: f64 = 1.0;
pub const TICK_IDLE: f64 = 3.0;
pub const TICK_BACKGROUND: f64 = 10.0;
pub const LOOKING: f64 = 5.0 * 60.0;
pub const QUOTA_TTL: f64 = 30.0 * 60.0;
pub const RECENT_TTL: f64 = 60.0;
pub const RECENT_FRESH: f64 = 10.0;
pub const RECENT_WATCHED_TTL: f64 = 30.0 * 60.0;
pub const RECENT_LIMIT: usize = 12;
pub const MAX_SYNC_JOBS: usize = 3;
pub const DEBOUNCE: f64 = 4.0;
pub const FOLLOWUP_DEBOUNCE: f64 = 10.0;
pub const MAX_DIRTY_WAIT: f64 = 30.0;
pub const SCHEDULER_MAX_SLEEP: f64 = 30.0;
pub const NETWORK_MAX_BACKOFF: f64 = 600.0;
pub const CHANGED_RETRY: f64 = 10.0;
pub const CHANGED_MAX_BACKOFF: f64 = 300.0;
pub const BISYNC_RETRIES: i64 = 3;
pub const BISYNC_RETRY_SLEEP: f64 = 5.0;
pub const SYNC_STATS_GROUP: &str = "global_stats";
pub const MOUNT_TIMEOUT: f64 = 90.0;
pub const MAX_WATCH_DIRS: usize = 100_000;
pub const MAX_BROWSE_ENTRIES: usize = 2_000;
pub const CLIENT_LINE_LIMIT: usize = 1 << 20;

pub const SYSTEM_DIRS: [&str; 15] = [
    "/usr", "/etc", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/proc", "/sys", "/dev", "/run",
    "/var", "/opt", "/srv", "/root",
];

pub const WAITING_KINDS: [&str; 3] = ["network", "lock", "busy"];

pub fn is_ignored_event_name(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^(?:\.~lock\..*#|~\$.*|\.~.*|.*\.tmp|.*\.temp|.*\.swp|.*\.swx|.*~|.*\.part|.*\.partial|.*\.crdownload|\.goutputstream-.*|4913|\.DS_Store|.*\.kate-swp)$",
        )
        .unwrap()
    });
    re.is_match(name)
}

#[derive(Debug, Clone)]
pub struct UserError {
    pub message: String,
    pub code: String,
}

impl UserError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: String::new(),
        }
    }

    pub fn with_code(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: code.into(),
        }
    }
}

impl fmt::Display for UserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UserError {}

impl From<RcError> for UserError {
    fn from(e: RcError) -> Self {
        Self::new(util::clean_error(&e.message, 300))
    }
}

#[derive(Debug, Clone)]
pub struct RemoteInfo {
    pub rtype: String,
    pub provider: ProviderMeta,
    pub warnings: Vec<Warning>,
    pub custom_client: bool,
}

#[derive(Debug, Clone)]
pub struct Drive {
    pub name: String,
    pub mount_state: String, // off | mounting | mounted | unmounting | error | waiting | foreign
    pub error: String,
    pub error_kind: String,
    pub retry_at: f64,
    pub backoff: f64,
    pub mount_point: String,
    pub kernel_path: String,
    pub mounted_fs: String,
    pub meta_path: String,
    pub data_path: String,
    pub uploads: i64,
    pub cache_bytes: i64,
    pub cache_files: i64,
    pub quota_busy: bool,
    pub lock: Arc<AsyncMutex<()>>,
}

impl Drive {
    pub fn new(name: String) -> Self {
        Self {
            name,
            mount_state: "off".to_string(),
            error: String::new(),
            error_kind: String::new(),
            retry_at: 0.0,
            backoff: 0.0,
            mount_point: String::new(),
            kernel_path: String::new(),
            mounted_fs: String::new(),
            meta_path: String::new(),
            data_path: String::new(),
            uploads: 0,
            cache_bytes: 0,
            cache_files: 0,
            quota_busy: false,
            lock: Arc::new(AsyncMutex::new(())),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Cursor {
    pub value: String,
    pub at: f64, // monotonic_secs()
    pub ids: Option<Arc<FolderIds>>,
}

#[derive(Debug, Clone)]
pub struct Folder {
    pub id: String,
    pub remote: String,
    pub path: String,
    pub local: String,
    pub paused: bool,
    pub label: String,
    pub excludes: Vec<String>,
    pub filters_md5: String,
    pub run_filters_md5: String,
    pub job_id: i64,
    pub job_started: f64,
    pub progress: Map<String, Value>,
    pub expected_checks: i64,
    pub initialized: bool,
    pub last_sync: f64,
    pub last_changes: i64,
    pub error: String,
    pub error_kind: String,
    pub attention: String,
    pub attention_code: String,
    pub next_due: f64,
    pub retry_at: f64,
    pub backoff: f64,
    pub dirty_since: f64,
    pub last_event: f64,
    pub run_had_changes: bool,
    pub dirty_during_run: bool,
    pub followup_only: bool,
    pub resync_reason: String,
    pub run_resync: bool,
    pub run_forced: bool,
    pub recovery_attempted: bool,
    pub force_next: bool,
    pub conflicts: Vec<String>,
    pub watching: bool,
    pub watch_error: String,
    pub moving: Vec<String>,
    pub rerun: bool,
    pub asked_for: bool,
    pub stopping: bool,
    pub watch_complete: bool,
    pub watch_pending: i64,
    pub watched_since: f64,
    pub watch_retry_at: f64,
    pub local_id: Option<(u64, u64)>,
    pub modify_since: f64,
    pub next_cursor: Option<Cursor>,
    pub cursor: Option<Cursor>,
    pub full_sync_at: f64,
    pub asking_cloud: String,
    pub list_again_at: f64,
}

impl Folder {
    pub fn new(
        id: String,
        remote: String,
        path: String,
        local: String,
        paused: bool,
        label: String,
        excludes: Vec<String>,
    ) -> Self {
        Self {
            id,
            remote,
            path,
            local,
            paused,
            label,
            excludes,
            filters_md5: String::new(),
            run_filters_md5: String::new(),
            job_id: 0,
            job_started: 0.0,
            progress: Map::new(),
            expected_checks: 0,
            initialized: false,
            last_sync: 0.0,
            last_changes: 0,
            error: String::new(),
            error_kind: String::new(),
            attention: String::new(),
            attention_code: String::new(),
            next_due: 0.0,
            retry_at: 0.0,
            backoff: 0.0,
            dirty_since: 0.0,
            last_event: 0.0,
            run_had_changes: false,
            dirty_during_run: false,
            followup_only: false,
            resync_reason: String::new(),
            run_resync: false,
            run_forced: false,
            recovery_attempted: false,
            force_next: false,
            conflicts: Vec::new(),
            watching: false,
            watch_error: String::new(),
            moving: Vec::new(),
            rerun: false,
            asked_for: false,
            stopping: false,
            watch_complete: false,
            watch_pending: 0,
            watched_since: 0.0,
            watch_retry_at: 0.0,
            local_id: None,
            modify_since: 0.0,
            next_cursor: None,
            cursor: None,
            full_sync_at: 0.0,
            asking_cloud: String::new(),
            list_again_at: 0.0,
        }
    }
}

pub struct SyncWorker {
    pub proc: AsyncMutex<Child>,
    pub rcc: RcClient,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthState {
    pub busy: bool,
    pub waiting: bool,
    pub url: String,
    pub prompt_state: String,
    pub prompt_help: String,
    pub error: String,
    pub success: String,
    pub remote: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransfersState {
    pub count: usize,
    pub speed: i64,
    pub names: Vec<String>,
}

pub type ClientTx = mpsc::Sender<String>;

pub fn clean_remote_path(raw: &str) -> Result<String, UserError> {
    let normalized = raw.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.contains(&"..") {
        return Err(UserError::new("Paths cannot contain '..'"));
    }
    Ok(parts.join("/"))
}

pub fn clean_remote_name(raw: &str) -> Result<String, UserError> {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>()
        .trim()
        .to_string();
    if clean.is_empty() {
        return Err(UserError::new(
            "Give the drive a name (letters, digits, '-' and '_')",
        ));
    }
    if clean.starts_with('-') {
        return Err(UserError::new("Names cannot start with '-'"));
    }
    Ok(clean)
}

pub fn parse_conflicts(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.contains("Renaming Path1 copy") || line.contains("Renaming Path2 copy") {
            let target = line
                .rsplit_once(" - ")
                .map(|(_, rhs)| rhs)
                .unwrap_or(line)
                .trim();
            if let Some(base) = Path::new(target).file_name().map(|s| s.to_string_lossy()) {
                let name = util::neutralize_controls(&base, false);
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

pub fn stats_speed(stats: &Value) -> i64 {
    let moving = stats
        .get("transferring")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let per_file: i64 = moving
        .iter()
        .map(|t| t.get("speedAvg").and_then(Value::as_f64).unwrap_or(0.0) as i64)
        .sum();
    if per_file > 0 {
        per_file
    } else if !moving.is_empty() {
        stats.get("speed").and_then(Value::as_f64).unwrap_or(0.0) as i64
    } else {
        0
    }
}

pub fn batch_result(r: Value) -> Result<Value, RcError> {
    let Some(obj) = r.as_object() else {
        return Ok(serde_json::json!({ "result": r }));
    };
    if obj.contains_key("error") && obj.contains_key("status") {
        let err = obj
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("rclone error")
            .to_string();
        let status = obj.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
        return Err(RcError::new(err, status));
    }
    Ok(r)
}
