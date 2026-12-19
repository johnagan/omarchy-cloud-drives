//! Safe, rotating `0600` file logger for the daemon.
//!
//! Keeps every log entry on one physical line (neutralizing terminal/bidi/line-break controls)
//! and prefixes continuation lines with `    | ` so untrusted filenames or error messages can
//! never forge a new timestamped log entry.

use crate::{paths, util};
use chrono::Local;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const MAX_BYTES: u64 = 1 << 20; // 1 MiB

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = 10,
    Info = 20,
    Warning = 30,
    Error = 40,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
        }
    }
}

struct Logger {
    min_level: Level,
    file_path: Option<PathBuf>,
    file: Option<File>,
    stderr: bool,
}

static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

pub fn init(verbose: bool) {
    let _ = paths::ensure_private_dir(&paths::state_dir());
    let path = paths::daemon_log();
    let file = open_log_file(&path).ok();
    let stderr = io::stderr().is_terminal() || std::env::var_os("JOURNAL_STREAM").is_some();
    let logger = Logger {
        min_level: if verbose { Level::Debug } else { Level::Info },
        file_path: Some(path),
        file,
        stderr,
    };
    let _ = LOGGER.set(Mutex::new(logger));
}

fn open_log_file(path: &PathBuf) -> io::Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(f)
}

pub fn format_entry(timestamp: &str, level: Level, target: &str, msg: &str) -> String {
    let clean = util::neutralize_controls(msg, true).replace('\n', "\n    | ");
    let first_line = format!("{timestamp} {} {target}: {clean}", level.as_str());
    first_line
}

pub fn log_msg(level: Level, target: &str, msg: &str) {
    let Some(lock) = LOGGER.get() else {
        return;
    };
    let Ok(mut guard) = lock.lock() else {
        return;
    };
    if level < guard.min_level {
        return;
    }

    let now = Local::now().format("%Y-%m-%d %H:%M:%S,%3f").to_string();
    let line = format_entry(&now, level, target, msg);

    if let Some(ref path) = guard.file_path.clone() {
        let should_rotate = guard
            .file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map(|m| m.len() >= MAX_BYTES)
            .unwrap_or(false);
        if should_rotate {
            guard.file = None;
            let backup = PathBuf::from(format!("{}.1", path.display()));
            let _ = fs::rename(path, backup);
            guard.file = open_log_file(path).ok();
        }
        if let Some(ref mut f) = guard.file {
            let _ = writeln!(f, "{line}");
        }
    }

    if guard.stderr {
        let clean = util::neutralize_controls(msg, true).replace('\n', "\n    | ");
        let _ = writeln!(io::stderr(), "{} {target}: {clean}", level.as_str());
    }
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        $crate::logging::log_msg($crate::logging::Level::Debug, "cloud-drives", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::log_msg($crate::logging::Level::Info, "cloud-drives", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::logging::log_msg($crate::logging::Level::Warning, "cloud-drives", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::logging::log_msg($crate::logging::Level::Error, "cloud-drives", &format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_lines_are_marked_and_escaped() {
        let s = format_entry("2026-01-01", Level::Info, "t", "hi\n2026-01-01 ERROR fake\x1b[31m");
        assert_eq!(s, "2026-01-01 INFO t: hi\n    | 2026-01-01 ERROR fake␛[31m");
    }
}
