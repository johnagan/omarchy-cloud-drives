//! User configuration (~/.config/cloud-drives/config.json) and runtime state
//! (~/.local/state/cloud-drives/state.json).

use crate::{filters, log_warn, paths};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const DEFAULT_FILTERS: &str = "\
# Files and folders that are never synced between the cloud and folders kept local.
# rclone filter syntax: https://rclone.org/filtering/
# Changing this file makes the next sync of every folder a full (safe, non-deleting) resync.
- .~lock.*#
- ~$*
- .~*
- *.tmp
- *.temp
- *.swp
- *.swx
- *~
- *.part
- *.partial
- *.crdownload
- .DS_Store
- ._*
- Thumbs.db
- desktop.ini
- .directory
- .Trash-*/**
- .goutputstream-*
# Obsidian keeps per-device window layout here; syncing it only produces conflicts
- .obsidian/workspace*.json
";

pub const SETTABLE_KEYS: [&str; 8] = [
    "cloud_root",
    "cache_max_size_gb",
    "cache_max_age",
    "cache_min_free_gb",
    "sync_interval_min",
    "work_offline",
    "notifications",
    "backup_days",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderSpec {
    pub id: String,
    pub path: String,
    pub local: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub excludes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RemoteConfig {
    #[serde(default)]
    pub label: Option<String>,
    /// Connection mode: "stream" (default) or "sync".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Whether this connection is active (mounted in stream mode, synced in sync mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Legacy field (old pre-mode configs): true meant streamed/mounted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(default)]
    pub mount_path: Option<String>,
    /// Folder selection for stream/sync: "all" (default), "include" (only selected), or "exclude"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_mode: Option<String>,
    /// Relative cloud folder paths included/excluded, e.g. ["Documents", "Photos/2024"]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folder_selection: Vec<String>,
    #[serde(default)]
    pub folders: Vec<FolderSpec>,
    #[serde(default)]
    pub hidden_hints: Vec<String>,
}

impl RemoteConfig {
    pub fn mode(&self) -> &str {
        match self.mode.as_deref() {
            Some("sync") => "sync",
            _ => "stream",
        }
    }

    pub fn is_stream(&self) -> bool {
        self.mode() == "stream"
    }

    pub fn is_sync(&self) -> bool {
        self.mode() == "sync"
    }

    pub fn is_enabled(&self) -> bool {
        if let Some(e) = self.enabled {
            return e;
        }
        self.stream.unwrap_or(false)
    }

    pub fn folder_mode(&self) -> &str {
        match self.folder_mode.as_deref() {
            Some("include") => "include",
            Some("exclude") => "exclude",
            _ => "all",
        }
    }
}

pub fn clean_folder_path(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw
        .split('/')
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") {
        return None;
    }
    Some(parts.join("/"))
}

pub fn normalize_folder_selection<I, S>(raw: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cleaned: Vec<String> = raw
        .into_iter()
        .filter_map(|s| clean_folder_path(s.as_ref()))
        .collect();
    cleaned.sort();
    cleaned.dedup();
    cleaned.sort_by_key(|p| p.split('/').count());
    let mut out: Vec<String> = Vec::new();
    for p in cleaned {
        if out
            .iter()
            .any(|q| p == *q || p.starts_with(&format!("{q}/")))
        {
            continue;
        }
        out.push(p);
    }
    out.sort();
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub version: u32,
    pub cloud_root: String,
    pub cache_max_size_gb: i64,
    pub cache_max_age: String,
    pub cache_min_free_gb: i64,
    pub sync_interval_min: i64,
    pub work_offline: bool,
    pub notifications: bool,
    pub backup_days: i64,
    pub remotes: BTreeMap<String, RemoteConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            cloud_root: "~/Cloud".to_string(),
            cache_max_size_gb: 20,
            cache_max_age: "720h".to_string(),
            cache_min_free_gb: 5,
            sync_interval_min: 5,
            work_offline: false,
            notifications: true,
            backup_days: 30,
            remotes: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn settings_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("cloud_root".into(), Value::String(self.cloud_root.clone()));
        m.insert("cache_max_size_gb".into(), Value::from(self.cache_max_size_gb));
        m.insert("cache_max_age".into(), Value::String(self.cache_max_age.clone()));
        m.insert("cache_min_free_gb".into(), Value::from(self.cache_min_free_gb));
        m.insert("sync_interval_min".into(), Value::from(self.sync_interval_min));
        m.insert("work_offline".into(), Value::Bool(self.work_offline));
        m.insert("notifications".into(), Value::Bool(self.notifications));
        m.insert("backup_days".into(), Value::from(self.backup_days));
        m
    }

    pub fn set_setting(&mut self, key: &str, value: &Value) -> Result<(), String> {
        let coerced = coerce(key, value)?;
        match key {
            "cloud_root" => self.cloud_root = coerced.as_str().unwrap().to_string(),
            "cache_max_size_gb" => self.cache_max_size_gb = coerced.as_i64().unwrap(),
            "cache_max_age" => self.cache_max_age = coerced.as_str().unwrap().to_string(),
            "cache_min_free_gb" => self.cache_min_free_gb = coerced.as_i64().unwrap(),
            "sync_interval_min" => self.sync_interval_min = coerced.as_i64().unwrap(),
            "work_offline" => self.work_offline = coerced.as_bool().unwrap(),
            "notifications" => self.notifications = coerced.as_bool().unwrap(),
            "backup_days" => self.backup_days = coerced.as_i64().unwrap(),
            _ => return Err(format!("Unknown setting '{key}'")),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SavedFolderState {
    #[serde(default)]
    pub initialized: bool,
    #[serde(default)]
    pub last_sync: f64,
    #[serde(default)]
    pub last_changes: i64,
    #[serde(default)]
    pub expected_checks: i64,
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default)]
    pub attention: String,
    #[serde(default)]
    pub attention_code: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub error_kind: String,
    #[serde(default)]
    pub filters_md5: String,
    #[serde(default)]
    pub resync_reason: String,
    #[serde(default)]
    pub recovery_attempted: bool,
    #[serde(default)]
    pub local_changes: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QuotaRecord {
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub used: i64,
    #[serde(default)]
    pub free: i64,
    #[serde(default)]
    pub at: f64,
    #[serde(default)]
    pub unsupported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SavedState {
    #[serde(default)]
    pub folders: BTreeMap<String, SavedFolderState>,
    #[serde(default)]
    pub quota: BTreeMap<String, QuotaRecord>,
    #[serde(default)]
    pub filters_md5: String,
    #[serde(default)]
    pub filters_changed: Option<bool>,
}

pub fn new_id() -> String {
    let mut bytes = [0u8; 4];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Write bytes to `path` via an exclusively created `0600` sibling temp file + fsync + rename.
/// Never follows a predictable `.tmp` link. If `follow_link` is true, resolves symlinks on `path`
/// first (e.g. dotfiles-managed `filters.txt`); if false, replaces a symlink at `path`.
pub fn write_bytes_atomic(path: &Path, data: &[u8], follow_link: bool) -> io::Result<()> {
    write_bytes_atomic_with(path, data, follow_link, None)
}

pub fn write_bytes_atomic_with(
    path: &Path,
    data: &[u8],
    follow_link: bool,
    preserve_times: Option<(libc::timespec, libc::timespec)>,
) -> io::Result<()> {
    let target = if follow_link {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    paths::ensure_private_dir(parent)?;

    let fname = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());

    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{fname}."))
        .suffix(".tmp")
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(parent)?;

    tmp.as_file_mut().write_all(data)?;
    tmp.as_file_mut().flush()?;
    tmp.as_file_mut().sync_all()?;

    if let Some((atime, mtime)) = preserve_times {
        use std::os::unix::io::AsRawFd;
        let times = [atime, mtime];
        unsafe {
            libc::futimens(tmp.as_file().as_raw_fd(), times.as_ptr());
        }
    }

    tmp.persist(&target).map_err(|e| e.error)?;
    Ok(())
}

pub fn write_json_atomic<T: Serialize>(path: &Path, data: &T) -> io::Result<()> {
    let mut s = serde_json::to_string_pretty(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    s.push('\n');
    write_bytes_atomic(path, s.as_bytes(), false)
}

pub fn is_settable(key: &str) -> bool {
    SETTABLE_KEYS.contains(&key)
}

pub fn coerce(key: &str, value: &Value) -> Result<Value, String> {
    match key {
        "work_offline" | "notifications" => {
            if let Some(b) = value.as_bool() {
                return Ok(Value::Bool(b));
            }
            let s = value_to_string(value).to_lowercase();
            match s.as_str() {
                "1" | "true" | "yes" | "on" => Ok(Value::Bool(true)),
                "0" | "false" | "no" | "off" => Ok(Value::Bool(false)),
                _ => Err(format!("{key} must be true or false")),
            }
        }
        "cache_max_size_gb" | "cache_min_free_gb" | "sync_interval_min" | "backup_days" => {
            let n = if let Some(i) = value.as_i64() {
                i
            } else {
                value_to_string(value)
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| format!("{key} must be an integer"))?
            };
            if n < 0 {
                return Err(format!("{key} cannot be negative"));
            }
            if key == "sync_interval_min" && n < 1 {
                return Err("sync_interval_min must be at least 1".to_string());
            }
            Ok(Value::from(n))
        }
        "cloud_root" | "cache_max_age" => {
            let text = value_to_string(value).trim().to_string();
            if text.is_empty() {
                return Err(format!("{key} cannot be empty"));
            }
            Ok(Value::String(text))
        }
        _ => Err(format!("Unknown setting '{key}'")),
    }
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn normalize_excludes(val: Option<&Value>) -> Option<Vec<String>> {
    let arr = val?.as_array()?;
    let mut out = Vec::new();
    for item in arr {
        let s = match item {
            Value::String(s) => s.as_str(),
            _ => continue,
        };
        if let Ok(p) = filters::clean_pattern(s)
            && !out.contains(&p)
        {
            out.push(p);
        }
        if out.len() >= filters::MAX_PATTERNS {
            break;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

pub fn normalize_remote_value(entry: &Value) -> RemoteConfig {
    let Some(obj) = entry.as_object() else {
        return RemoteConfig::default();
    };
    let mut folders = Vec::new();
    if let Some(arr) = obj.get("folders").and_then(Value::as_array) {
        for f in arr {
            let Some(fo) = f.as_object() else { continue };
            let Some(local) = fo.get("local").and_then(Value::as_str) else {
                continue;
            };
            let id = fo
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(new_id);
            let path = fo
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim_matches('/')
                .to_string();
            let paused = fo.get("paused").and_then(Value::as_bool).unwrap_or(false);
            let label = fo
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let excludes = normalize_excludes(fo.get("excludes"));
            folders.push(FolderSpec {
                id,
                path,
                local: local.to_string(),
                paused,
                label,
                excludes,
            });
        }
    }
    let label = obj
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let legacy_stream = obj.get("stream").and_then(Value::as_bool);
    let mode_raw = obj
        .get("mode")
        .and_then(Value::as_str)
        .map(|s| match s {
            "sync" => "sync".to_string(),
            _ => "stream".to_string(),
        });
    let enabled = obj.get("enabled").and_then(Value::as_bool);
    let mount_path = obj
        .get("mount_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let folder_mode = obj
        .get("folder_mode")
        .and_then(Value::as_str)
        .map(|s| match s {
            "include" => "include".to_string(),
            "exclude" => "exclude".to_string(),
            _ => "all".to_string(),
        });
    let folder_selection = obj
        .get("folder_selection")
        .and_then(Value::as_array)
        .map(|arr| {
            normalize_folder_selection(arr.iter().filter_map(Value::as_str))
        })
        .unwrap_or_default();
    let mut hidden_hints: Vec<String> = obj
        .get("hidden_hints")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(value_to_string)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    hidden_hints.sort();
    hidden_hints.dedup();
    RemoteConfig {
        label,
        mode: mode_raw,
        enabled,
        stream: legacy_stream,
        mount_path,
        folder_mode,
        folder_selection,
        folders,
        hidden_hints,
    }
}

fn tildify(path: &std::path::Path) -> String {
    let home = paths::expand("~");
    if let Ok(rest) = path.strip_prefix(&home) {
        if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rest.to_string_lossy())
        }
    } else {
        path.to_string_lossy().into_owned()
    }
}

fn derive_cloud_root_from_legacy(map: &Map<String, Value>) -> Option<String> {
    let mount = map
        .get("mount_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let local = map
        .get("local_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match (mount, local) {
        (Some(m), Some(l)) => {
            let mp = paths::expand(m);
            let lp = paths::expand(l);
            if let (Some(mpar), Some(lpar)) = (mp.parent(), lp.parent())
                && mpar == lpar
            {
                return Some(tildify(mpar));
            }
            mp.parent()
                .map(tildify)
                .or_else(|| Some("~/Cloud".to_string()))
        }
        (Some(m), None) | (None, Some(m)) => Some(
            paths::expand(m)
                .parent()
                .map(tildify)
                .unwrap_or_else(|| "~/Cloud".to_string()),
        ),
        (None, None) => None,
    }
}

pub fn load() -> Result<Config, String> {
    let path = paths::config_file();
    let raw = match fs::read_to_string(&path) {
        Ok(s) => {
            let v: Value = serde_json::from_str(&s).map_err(|e| {
                format!(
                    "Could not load {}; existing configuration left unchanged: {e}",
                    path.display()
                )
            })?;
            if !v.is_object() {
                return Err(format!(
                    "Could not load {}; existing configuration left unchanged: expected a JSON object",
                    path.display()
                ));
            }
            Some(v)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "Could not load {}; existing configuration left unchanged: {e}",
                path.display()
            ));
        }
    };

    let fresh = raw.is_none();
    let mut cfg = Config::default();
    let mut changed = fresh;
    if let Some(Value::Object(map)) = raw {
        let legacy_mount_root = map
            .get("mount_root")
            .and_then(Value::as_str)
            .map(str::to_string);
        let legacy_local_root = map
            .get("local_root")
            .and_then(Value::as_str)
            .map(str::to_string);

        if !map
            .get("cloud_root")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            if let Some(derived) = derive_cloud_root_from_legacy(&map) {
                cfg.cloud_root = derived;
            }
            changed = true;
        }
        if map.contains_key("mount_root") || map.contains_key("local_root") {
            changed = true;
        }

        for (k, v) in map {
            if k == "remotes" {
                if let Value::Object(rmap) = v {
                    for (rname, rval) in rmap {
                        let mut rc = normalize_remote_value(&rval);
                        // Migrate old ~/Cloud/Sync/... folder paths to the new cloud_root layout
                        if let Some(ref old_lr) = legacy_local_root {
                            let old_abs = paths::expand(old_lr);
                            let new_abs = paths::expand(&cfg.cloud_root);
                            for fs in &mut rc.folders {
                                let fabs = paths::expand(&fs.local);
                                if let Ok(rest) = fabs.strip_prefix(&old_abs) {
                                    fs.local = new_abs.join(rest).to_string_lossy().into_owned();
                                    changed = true;
                                }
                            }
                        }
                        // Migrate old mount_path under mount_root into cloud_root
                        if let Some(ref old_mr) = legacy_mount_root
                            && let Some(ref mut mp) = rc.mount_path
                        {
                            let old_abs = paths::expand(old_mr);
                            let fabs = paths::expand(mp);
                            if let Ok(rest) = fabs.strip_prefix(&old_abs) {
                                let new_abs = paths::expand(&cfg.cloud_root);
                                *mp = new_abs.join(rest).to_string_lossy().into_owned();
                                changed = true;
                            }
                        }
                        if let Some(ref mt) = rc.mount_path {
                            let new_abs = paths::expand(&cfg.cloud_root);
                            if paths::expand(mt) == new_abs.join(&rname) {
                                rc.mount_path = None;
                                changed = true;
                            }
                        }
                        if rc.mode.is_none() {
                            rc.mode = Some("stream".to_string());
                            changed = true;
                        }
                        if rc.enabled.is_none() {
                            rc.enabled = Some(rc.stream.unwrap_or(false));
                            changed = true;
                        }
                        rc.stream = None;
                        cfg.remotes.insert(rname, rc);
                    }
                }
            } else if is_settable(&k) {
                let _ = cfg.set_setting(&k, &v);
            }
        }
    }
    if changed {
        let _ = save(&cfg);
    }
    Ok(cfg)
}

pub fn save(cfg: &Config) -> io::Result<()> {
    write_json_atomic(&paths::config_file(), cfg)
}

pub fn ensure_filters() -> PathBuf {
    let path = paths::filters_file();
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = paths::ensure_private_dir(parent);
        }
        // O_CREAT | O_EXCL: never truncate another writer or a dangling symlink target.
        if let Ok(mut f) = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            let _ = f.write_all(DEFAULT_FILTERS.as_bytes());
        }
    }
    path
}

pub fn load_state() -> SavedState {
    let path = paths::state_file();
    match fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                log_warn!("could not read {}: {e}", path.display());
            }
            SavedState::default()
        }
    }
}

pub fn save_state(state: &SavedState) {
    if let Err(e) = write_json_atomic(&paths::state_file(), state) {
        log_warn!("could not save state: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_folder_selection() {
        let got = normalize_folder_selection([
            "/Documents/",
            "Documents",
            "Documents/Notes",
            " Photos / 2024/ ",
            "../escape",
            "",
            "..",
        ]);
        assert_eq!(got, vec!["Documents".to_string(), "Photos/2024".to_string()]);
    }

    #[test]
    fn remote_config_defaults_and_accessors() {
        let rc = RemoteConfig::default();
        assert_eq!(rc.mode(), "stream");
        assert_eq!(rc.folder_mode(), "all");
        assert!(!rc.is_enabled());
        assert!(rc.is_stream());
        assert!(!rc.is_sync());
    }
}
