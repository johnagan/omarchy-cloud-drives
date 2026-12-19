//! Where Cloud Drives keeps its files. Everything follows the XDG base directory spec.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub const APP: &str = "cloud-drives";
#[allow(dead_code)]
pub const APP_ID: &str = "johnagan.cloud-drives";
pub const APP_NAME: &str = "Cloud Drives";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// AF_UNIX socket paths are limited to 108 bytes including the NUL terminator.
const MAX_SOCKET_PATH: usize = 100;

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn xdg(var: &str, fallback: PathBuf) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => fallback,
    }
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", home_dir().join(".config")).join(APP)
}

pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", home_dir().join(".local").join("state")).join(APP)
}

pub fn runtime_dir() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    let fallback = PathBuf::from(format!("/tmp/{APP}-{uid}"));
    let path = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(base) if !base.is_empty() => PathBuf::from(base).join(APP),
        _ => fallback.clone(),
    };
    if path.as_os_str().as_bytes().len() + b"/sync-00000000.sock".len() > MAX_SOCKET_PATH {
        fallback
    } else {
        path
    }
}

/// Create/validate the socket directory without following symlinks.
///
/// Every ancestor must prevent other users from replacing its children. Root's sticky /tmp
/// is safe only because we also check ownership of each child. Never chmod an existing
/// directory: it may belong to somebody else, or contain files planted while writable by others.
pub fn ensure_runtime_dir() -> io::Result<PathBuf> {
    let path = runtime_dir();
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Unsafe {APP_NAME} runtime directory: {}", path.display()),
        ));
    }

    let uid = unsafe { libc::getuid() };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    let parts: Vec<CString> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => CString::new(s.as_bytes()).ok(),
            _ => None,
        })
        .collect();

    if parts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Unsafe {APP_NAME} runtime directory: {}", path.display()),
        ));
    }

    let root_c = CString::new("/").unwrap();
    let mut fd = unsafe { libc::open(root_c.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let res = (|| -> io::Result<()> {
        let total = parts.len();
        for (idx, part) in parts.iter().enumerate() {
            let mk = unsafe { libc::mkdirat(fd, part.as_ptr(), 0o700) };
            if mk < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err);
                }
            }
            let child = unsafe { libc::openat(fd, part.as_ptr(), flags) };
            if child < 0 {
                return Err(io::Error::last_os_error());
            }
            unsafe { libc::close(fd) };
            fd = child;

            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let mode = st.st_mode & 0o7777;
            let is_last = idx + 1 == total;
            let safe = if is_last {
                st.st_uid == uid && mode == 0o700
            } else {
                (st.st_uid == 0 || st.st_uid == uid)
                    && ((mode & 0o022) == 0 || (st.st_uid == 0 && (mode & libc::S_ISVTX) != 0))
            };
            if !safe {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Unsafe {APP_NAME} runtime directory: {}", path.display()),
                ));
            }
        }
        Ok(())
    })();

    unsafe { libc::close(fd) };
    res.map(|()| path)
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn filters_file() -> PathBuf {
    config_dir().join("filters.txt")
}

pub fn folder_filters_file(folder_id: &str) -> PathBuf {
    state_dir().join("filters").join(format!("{folder_id}.txt"))
}

pub fn state_file() -> PathBuf {
    state_dir().join("state.json")
}

pub fn daemon_socket() -> PathBuf {
    runtime_dir().join("daemon.sock")
}

pub fn daemon_lock() -> PathBuf {
    runtime_dir().join("daemon.lock")
}

pub fn rclone_socket() -> PathBuf {
    runtime_dir().join("rclone.sock")
}

pub fn sync_socket(folder_id: &str) -> PathBuf {
    runtime_dir().join(format!("sync-{folder_id}.sock"))
}

pub fn rclone_log() -> PathBuf {
    state_dir().join("rclone.log")
}

pub fn daemon_log() -> PathBuf {
    state_dir().join("daemon.log")
}

pub fn bisync_dir(folder_id: &str) -> PathBuf {
    state_dir().join("bisync").join(folder_id)
}

pub fn rclone_filters_file(folder_id: &str) -> PathBuf {
    bisync_dir(folder_id).join("filters.txt")
}

pub fn link_dir() -> PathBuf {
    state_dir().join("l")
}

pub fn backup_root() -> PathBuf {
    state_dir().join("backups")
}

pub fn backup_dir(folder_id: &str) -> PathBuf {
    backup_root().join(folder_id)
}

pub fn systemd_unit_file() -> PathBuf {
    xdg("XDG_CONFIG_HOME", home_dir().join(".config"))
        .join("systemd")
        .join("user")
        .join(format!("{APP}.service"))
}

/// Create a directory only this user can read, tightening it if it already exists.
pub fn ensure_private_dir(path: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    Ok(path.to_path_buf())
}

/// Expand `~` and make absolute lexically without touching the filesystem
/// (a dead FUSE mount would hang canonicalize/realpath).
pub fn expand(raw: &str) -> PathBuf {
    let expanded = if raw == "~" {
        home_dir()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(raw)
    };

    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(expanded)
    };

    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// Whether `child` is `parent` or lies inside it (purely lexical).
pub fn is_within(child: &Path, parent: &Path) -> bool {
    let c = child.to_string_lossy();
    let p = parent.to_string_lossy();
    let cs = c.trim_end_matches('/');
    let ps = p.trim_end_matches('/');
    if ps.is_empty() {
        return true;
    }
    cs == ps || cs.starts_with(&format!("{ps}/"))
}

pub fn overlaps(a: &Path, b: &Path) -> bool {
    is_within(a, b) || is_within(b, a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_and_overlap() {
        assert!(is_within(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(is_within(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!is_within(Path::new("/a/bc"), Path::new("/a/b")));
        assert!(overlaps(Path::new("/a/b"), Path::new("/a/b/c")));
        assert_eq!(expand("/a/b/../c/./d"), PathBuf::from("/a/c/d"));
    }
}
