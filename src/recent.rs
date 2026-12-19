//! Recently used cloud files, found without touching any mount.

use serde::{Deserialize, Serialize};
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const MAX_SCAN_ENTRIES: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentFile {
    pub name: String,
    pub path: String,
    pub folder: String,
    pub remote: String,
    pub where_: String,
    #[serde(rename = "modifiedTs")]
    pub modified_ts: i64,
    #[serde(rename = "sizeBytes")]
    pub size_bytes: u64,
}

impl RecentFile {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "path": self.path,
            "folder": self.folder,
            "remote": self.remote,
            "where": self.where_,
            "modifiedTs": self.modified_ts,
            "sizeBytes": self.size_bytes,
        })
    }
}

#[derive(Debug, Clone)]
struct EntryItem {
    mtime_ns: i128,
    mtime_secs: i64,
    path: PathBuf,
    size: u64,
}

impl PartialEq for EntryItem {
    fn eq(&self, other: &Self) -> bool {
        self.mtime_ns == other.mtime_ns && self.path == other.path
    }
}
impl Eq for EntryItem {}
impl PartialOrd for EntryItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for EntryItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.mtime_ns
            .cmp(&other.mtime_ns)
            .then_with(|| self.path.cmp(&other.path))
    }
}

fn walk_newest<F>(
    root: &Path,
    limit: usize,
    mut budget: usize,
    skip_hidden: bool,
    mut skip: Option<F>,
) -> Vec<EntryItem>
where
    F: FnMut(&str, bool) -> bool,
{
    if limit == 0 {
        return Vec::new();
    }
    let mut heap: BinaryHeap<Reverse<EntryItem>> = BinaryHeap::with_capacity(limit + 1);
    let root_str = root.to_string_lossy().trim_end_matches('/').to_string();
    let prefix_len = root_str.len() + 1;
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        if budget == 0 {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in rd {
            if budget == 0 {
                break;
            }
            budget -= 1;
            let Ok(entry) = entry_res else { continue };
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy();
            if skip_hidden && name.starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let is_dir = ft.is_dir();
            let path = entry.path();
            if let Some(ref mut skip_fn) = skip {
                let pstr = path.to_string_lossy();
                let rel = pstr.get(prefix_len..).unwrap_or("");
                if skip_fn(rel, is_dir) {
                    continue;
                }
            }
            if is_dir {
                stack.push(path);
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let mtime_secs = meta.mtime();
            let mtime_ns = (mtime_secs as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
            let item = EntryItem {
                mtime_ns,
                mtime_secs,
                path,
                size: meta.size(),
            };
            if heap.len() < limit {
                heap.push(Reverse(item));
            } else if let Some(min_top) = heap.peek()
                && item > min_top.0
            {
                heap.pop();
                heap.push(Reverse(item));
            }
        }
    }

    heap.into_iter().map(|r| r.0).collect()
}

pub fn from_vfs_cache(
    meta_root: &str,
    data_root: &str,
    mount_point: &str,
    remote: &str,
    limit: usize,
) -> Vec<RecentFile> {
    let mut out = Vec::new();
    let meta_path = Path::new(meta_root);
    if meta_root.is_empty() || !meta_path.is_dir() {
        return out;
    }
    let data_base = Path::new(data_root);
    let mount_base = Path::new(mount_point);

    for item in walk_newest::<fn(&str, bool) -> bool>(
        meta_path,
        limit,
        MAX_SCAN_ENTRIES,
        false,
        None,
    ) {
        let Ok(rel) = item.path.strip_prefix(meta_path) else {
            continue;
        };
        let Some(name) = rel.file_name().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let size = fs::metadata(data_base.join(rel))
            .map(|m| m.len())
            .unwrap_or(0);
        let folder = rel
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/".to_string());
        out.push(RecentFile {
            name,
            path: mount_base.join(rel).to_string_lossy().into_owned(),
            folder,
            remote: remote.to_string(),
            where_: "stream".to_string(),
            modified_ts: item.mtime_secs,
            size_bytes: size,
        });
    }
    out
}

pub fn from_local_folder<F>(
    local_root: &str,
    remote: &str,
    remote_path: &str,
    limit: usize,
    skip: Option<F>,
) -> Vec<RecentFile>
where
    F: FnMut(&str, bool) -> bool,
{
    let mut out = Vec::new();
    let root = Path::new(local_root);
    if !root.is_dir() {
        return out;
    }
    for item in walk_newest(root, limit, MAX_SCAN_ENTRIES, true, skip) {
        let Ok(rel) = item.path.strip_prefix(root) else {
            continue;
        };
        let Some(name) = rel.file_name().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        let rel_dir = rel
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let shown = match (remote_path.is_empty(), rel_dir.is_empty()) {
            (true, true) => "/".to_string(),
            (false, true) => remote_path.to_string(),
            (true, false) => rel_dir,
            (false, false) => format!("{remote_path}/{rel_dir}"),
        };
        out.push(RecentFile {
            name,
            path: item.path.to_string_lossy().into_owned(),
            folder: shown,
            remote: remote.to_string(),
            where_: "local".to_string(),
            modified_ts: item.mtime_secs,
            size_bytes: item.size,
        });
    }
    out
}

pub fn merge<'a, I>(groups: I, limit: usize) -> Vec<RecentFile>
where
    I: IntoIterator<Item = &'a Vec<RecentFile>>,
{
    let mut all: Vec<RecentFile> = groups.into_iter().flat_map(|g| g.iter().cloned()).collect();
    all.sort_by(|a, b| b.modified_ts.cmp(&a.modified_ts));
    let mut seen = HashSet::new();
    let mut merged = Vec::with_capacity(limit);
    for item in all {
        if seen.insert(item.path.clone()) {
            merged.push(item);
            if merged.len() >= limit {
                break;
            }
        }
    }
    merged
}
