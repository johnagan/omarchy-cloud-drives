//! Blocking filesystem operations run on Tokio's blocking pool.

use crate::daemon::types::UserError;
use crate::{compiled_filters, config, filters, paths, util};
use chrono::NaiveDate;
use md5::{Digest, Md5};
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn prepare_mount_point(path: &str) -> Result<(), UserError> {
    fs::create_dir_all(path).map_err(|e| UserError::new(format!("Can't create {path}: {e}")))?;
    let mut rd =
        fs::read_dir(path).map_err(|e| UserError::new(format!("Can't read {path}: {e}")))?;
    if rd.next().is_some() {
        return Err(UserError::new(format!(
            "The mount folder {path} is not empty. Move its files away or pick another location."
        )));
    }
    Ok(())
}

pub fn remove_empty_dir(path: &str) {
    let _ = fs::remove_dir(path);
}

/// How `/proc/self/mountinfo` names a mount at `path`: resolve parent only, never the mount.
pub fn kernel_path(path: &str) -> String {
    let p = Path::new(path);
    let parent = p.parent().unwrap_or_else(|| Path::new("/"));
    let base = p.file_name().unwrap_or_default();
    let real_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    real_parent.join(base).to_string_lossy().into_owned()
}

pub fn probe(path: &str) -> bool {
    fs::metadata(path).is_ok()
}

pub fn top_dirs(path: &str, limit: usize) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            names.push(name);
            if names.len() >= limit {
                break;
            }
        }
    }
    Ok(names)
}

pub fn list_dirs(path: &str, limit: usize) -> io::Result<Vec<String>> {
    let mut names = top_dirs(path, limit)?;
    names.sort_by_key(|a| a.to_lowercase());
    Ok(names)
}

fn child_dirs<F>(dir: &str, skip: &mut Option<F>) -> (Vec<String>, bool)
where
    F: FnMut(&str) -> bool,
{
    let mut children = Vec::new();
    let mut read_ok = true;
    match fs::read_dir(dir) {
        Ok(rd) => {
            for entry_res in rd {
                match entry_res {
                    Ok(entry) => match entry.file_type() {
                        Ok(ft) if ft.is_dir() => {
                            let p = entry.path().to_string_lossy().into_owned();
                            if skip.as_mut().is_none_or(|f| !f(&p)) {
                                children.push(p);
                            }
                        }
                        Ok(_) => {}
                        Err(_) => read_ok = false,
                    },
                    Err(_) => read_ok = false,
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => read_ok = false,
    }
    (children, read_ok)
}

pub fn collect_dirs<F>(top: &str, limit: usize, mut skip: Option<F>) -> (Vec<String>, bool)
where
    F: FnMut(&str) -> bool,
{
    let mut found = Vec::new();
    let mut stack = vec![top.to_string()];
    let mut complete = true;
    while let Some(d) = stack.pop() {
        if found.len() >= limit {
            stack.push(d);
            break;
        }
        let (children, ok) = child_dirs(&d, &mut skip);
        found.push(d);
        stack.extend(children);
        complete = complete && ok;
    }
    (found, complete && stack.is_empty())
}

pub fn new_child_dirs<F>(
    dirs: &[String],
    known: &HashSet<String>,
    mut skip: Option<F>,
) -> (Vec<String>, bool)
where
    F: FnMut(&str) -> bool,
{
    let mut new = Vec::new();
    let mut complete = true;
    for d in dirs {
        let (children, ok) = child_dirs(d, &mut skip);
        for c in children {
            if !known.contains(&c) {
                new.push(c);
            }
        }
        complete = complete && ok;
    }
    (new, complete)
}

fn dir_id(path: &str) -> io::Result<(u64, u64)> {
    let m = fs::metadata(path)?;
    Ok((m.dev(), m.ino()))
}

fn is_local_fs(fstype: &str) -> bool {
    matches!(
        fstype,
        "ext2" | "ext3" | "ext4" | "btrfs" | "xfs" | "f2fs" | "bcachefs" | "zfs" | "tmpfs"
    )
}

pub fn local_id(local: &str) -> io::Result<Option<(u64, u64)>> {
    let id = dir_id(local)?;
    let real = fs::canonicalize(local)?.to_string_lossy().into_owned();
    let mounts = util::read_mountinfo();
    let holder = mounts
        .iter()
        .filter(|(m, _)| {
            real == **m || real.starts_with(&format!("{}/", m.trim_end_matches('/')))
        })
        .max_by_key(|(m, _)| m.len());
    let Some((_, entry)) = holder else {
        return Ok(None);
    };
    if !is_local_fs(&entry.fstype) {
        return Ok(None);
    }
    let prefix = format!("{}/", real.trim_end_matches('/'));
    if mounts.keys().any(|m| m.starts_with(&prefix)) {
        return Ok(None);
    }
    Ok(Some(id))
}

pub fn watches_see_all(local: &str, expected: (u64, u64)) -> bool {
    local_id(local).ok().flatten() == Some(expected)
}

pub fn relative(path: &str, top: &str) -> String {
    let prefix = format!("{}/", top.trim_end_matches('/'));
    if let Some(rest) = path.strip_prefix(&prefix) {
        rest.to_string()
    } else if path == top {
        ".".to_string()
    } else {
        path.to_string()
    }
}

fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    hex::encode(h.finalize())
}

fn md5_file(filters_file: &Path) -> PathBuf {
    let name = filters_file
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    filters_file.with_file_name(format!("{name}.md5"))
}

fn stored_md5(filters_file: &Path) -> String {
    fs::read_to_string(md5_file(filters_file)).unwrap_or_default()
}

fn compiled_rules_digest(path: &Path) -> String {
    let Ok(data) = fs::read(path) else {
        return String::new();
    };
    if stored_md5(path) != md5_hex(&data) {
        return String::new();
    }
    compiled_filters::compiled_digest(&String::from_utf8_lossy(&data))
}

pub fn write_if_changed(path: &Path, data: &[u8], follow_link: bool) -> io::Result<()> {
    let is_sym = fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if (follow_link || !is_sym) && fs::read(path).ok().as_deref() == Some(data) {
        return Ok(());
    }
    config::write_bytes_atomic(path, data, follow_link)
}

pub fn rclone_filters(fid: &str, rules: &str, source: &Path) -> io::Result<PathBuf> {
    let data = fs::read(source)?;
    let normalized = String::from_utf8(data.clone())
        .ok()
        .map(|s| s.replace("\r\n", "\n"));
    let exact = normalized.as_deref() == Some(rules);
    let out = if exact {
        compiled_filters::compile_rules(rules).into_bytes()
    } else {
        data.clone()
    };
    let path = paths::rclone_filters_file(fid);
    let md5 = md5_file(&path);
    if fs::symlink_metadata(&md5).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = fs::remove_file(&md5);
    }
    if !md5.exists() {
        if stored_md5(source) == md5_hex(&data) {
            write_if_changed(&md5, md5_hex(&out).as_bytes(), false)?;
        }
    } else if exact && compiled_rules_digest(&path) == filters::digest(rules) {
        write_if_changed(&md5, md5_hex(&out).as_bytes(), false)?;
    }
    write_if_changed(&path, &out, false)?;
    Ok(path)
}

pub fn ensure_link(fid: &str, target: &str) -> io::Result<String> {
    let dir = paths::ensure_private_dir(&paths::link_dir())?;
    let link = dir.join(fid);
    match fs::read_link(&link) {
        Ok(existing) if existing == Path::new(target) => {
            return Ok(link.to_string_lossy().into_owned());
        }
        Ok(_) => {
            let _ = fs::remove_file(&link);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            let _ = fs::remove_file(&link);
        }
    }
    std::os::unix::fs::symlink(target, &link)?;
    Ok(link.to_string_lossy().into_owned())
}

pub fn session_name_length(remote_spec: &str, link: &str) -> usize {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[\\/:?*<>|]").unwrap());
    let canon = |s: &str| {
        let trimmed = s.trim_matches(['\\', '/']);
        re.replace_all(trimmed, "_").len()
    };
    canon(remote_spec) + 2 + canon(link) + ".path1.lst-dry-new".len()
}

pub fn dir_nonempty(path: &str) -> bool {
    fs::read_dir(path)
        .ok()
        .and_then(|mut rd| rd.next())
        .is_some()
}

pub fn prune_backups(root: &str, days: i64) {
    let cutoff = util::now_unix() - (days.max(0) as f64) * 86400.0;
    let Ok(folders) = fs::read_dir(root) else {
        return;
    };
    for folder in folders.flatten() {
        let Ok(dated) = fs::read_dir(folder.path()) else {
            continue;
        };
        for d in dated.flatten() {
            let name = d.file_name().to_string_lossy().into_owned();
            if let Ok(date) = NaiveDate::parse_from_str(&name, "%Y-%m-%d") {
                let ts = date
                    .and_hms_opt(0, 0, 0)
                    .map(|dt| dt.and_utc().timestamp() as f64)
                    .unwrap_or(f64::INFINITY);
                if ts < cutoff {
                    let _ = fs::remove_dir_all(d.path());
                }
            }
        }
    }
}

pub fn count_files(root: &str, limit: usize) -> usize {
    let mut count = 0usize;
    let mut stack = vec![PathBuf::from(root)];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else {
                count += 1;
                if count >= limit {
                    return count;
                }
            }
        }
    }
    count
}
