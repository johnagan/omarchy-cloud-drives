//! Small helpers shared by the daemon and the CLI.

use regex::Regex;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs_f64()
}

/// CLOCK_BOOTTIME - CLOCK_MONOTONIC in seconds. Grows across system suspend.
pub fn boottime_offset() -> f64 {
    let mono = clock_secs(libc::CLOCK_MONOTONIC);
    let boot = clock_secs(libc::CLOCK_BOOTTIME);
    boot - mono
}

pub fn monotonic_secs() -> f64 {
    clock_secs(libc::CLOCK_MONOTONIC)
}

fn clock_secs(clock_id: libc::clockid_t) -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(clock_id, &mut ts);
    }
    ts.tv_sec as f64 + (ts.tv_nsec as f64) * 1e-9
}

/// Configure a child process to receive SIGTERM if its spawning thread exits.
///
/// # Safety
/// Must be called inside `Command::pre_exec` right before exec.
pub unsafe fn set_pdeathsig(parent_pid: libc::pid_t) -> io::Result<()> {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0);
        if libc::getppid() != parent_pid {
            libc::_exit(1);
        }
    }
    Ok(())
}

/// Render untrusted display text visibly, without changing operational paths.
///
/// C0/C1 controls, bidi overrides, and Unicode line separators are rendered visibly so
/// cloud filenames cannot forge terminal escape commands or spoof log lines.
pub fn neutralize_controls(text: &str, multiline: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        let is_ctrl = code <= 0x1F
            || (0x7F..=0x9F).contains(&code)
            || code == 0x061C
            || code == 0x200E
            || code == 0x200F
            || (0x2028..=0x202E).contains(&code)
            || (0x2066..=0x2069).contains(&code);
        if !is_ctrl {
            out.push(ch);
            continue;
        }
        if multiline && code == 0x0A {
            out.push('\n');
        } else if code < 0x20 {
            if let Some(pic) = char::from_u32(0x2400 + code) {
                out.push(pic);
            }
        } else if code == 0x7F {
            out.push('␡');
        } else if code <= 0x9F {
            out.push_str(&format!("\\x{code:02x}"));
        } else {
            out.push_str(&format!("\\u{code:04x}"));
        }
    }
    out
}

pub fn is_secret_key(key: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)pass|secret|token|2fa|key_id|private|credential").unwrap()
    })
    .is_match(key)
}

pub fn redact(text: &str, secrets: &[&str]) -> String {
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN_RE.get_or_init(|| {
        Regex::new(r#"("(?:access_token|refresh_token|id_token)"\s*:\s*")[^"]*(")"#).unwrap()
    });
    let mut out = re.replace_all(text, "${1}***${2}").into_owned();
    for secret in secrets {
        if secret.len() >= 3 {
            out = out.replace(secret, "***");
        }
    }
    out
}

/// One readable line out of an rclone error: no timestamps, no control characters, bounded.
pub fn clean_error(text: &str, limit: usize) -> String {
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX_RE.get_or_init(|| {
        Regex::new(
            r"^\d{4}/\d{2}/\d{2} \d{2}:\d{2}:\d{2} (?:ERROR|CRITICAL|NOTICE|INFO|DEBUG)\s*: ",
        )
        .unwrap()
    });

    let lines: Vec<String> = text
        .lines()
        .map(|l| prefix.replace(l, "").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let prose: Vec<&String> = lines
        .iter()
        .filter(|l| {
            !l.starts_with('[')
                && !l.starts_with(']')
                && !l.starts_with('{')
                && !l.starts_with('}')
                && !l.starts_with('"')
                && !l.starts_with("Details:")
                && !l.starts_with(',')
        })
        .collect();

    let mut msg = if !prose.is_empty() && prose.len() == lines.len() {
        prose.last().unwrap().to_string()
    } else if let Some(first) = prose.first() {
        (*first).clone()
    } else if let Some(last) = lines.last() {
        last.clone()
    } else {
        String::new()
    };

    if let Some(last) = lines.last()
        && last.starts_with(',')
        && *last != msg
    {
        let trimmed = last.trim_matches(|c| c == ',' || c == ' ');
        msg.push_str(&format!(" ({trimmed})"));
    }

    let msg = neutralize_controls(&msg, false);
    if msg.chars().count() <= limit {
        msg
    } else {
        let mut s: String = msg.chars().take(limit.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

#[derive(Debug, Clone)]
pub struct MountEntry {
    pub fstype: String,
    pub source: String,
}

fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d1 = bytes[i + 1];
            let d2 = bytes[i + 2];
            let d3 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
                && (b'0'..=b'7').contains(&d3)
            {
                let val = ((d1 - b'0') << 6) | ((d2 - b'0') << 3) | (d3 - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Mount points of this namespace -> MountEntry. Reads `/proc/self/mountinfo`, never touches mounts.
pub fn read_mountinfo() -> HashMap<String, MountEntry> {
    let mut mounts = HashMap::new();
    let Ok(data) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return mounts;
    };
    for line in data.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let lfields: Vec<&str> = left.split_whitespace().collect();
        let rfields: Vec<&str> = right.split_whitespace().collect();
        if lfields.len() < 5 || rfields.len() < 2 {
            continue;
        }
        mounts.insert(
            unescape_mount_field(lfields[4]),
            MountEntry {
                fstype: rfields[0].to_string(),
                source: unescape_mount_field(rfields[1]),
            },
        );
    }
    mounts
}

/// Cheap online check: is there an IPv4 or IPv6 default route at all?
pub fn has_default_route() -> bool {
    match std::fs::read_to_string("/proc/net/route") {
        Ok(content) => {
            for line in content.lines().skip(1) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() > 3
                    && parts[1] == "00000000"
                    && let Ok(flags) = u32::from_str_radix(parts[3], 16)
                    && (flags & 0x1) != 0
                {
                    return true;
                }
            }
        }
        Err(_) => return true, // can't tell: assume online rather than stalling everything
    }
    if let Ok(content) = std::fs::read_to_string("/proc/net/ipv6_route") {
        let zeros = "0".repeat(32);
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 10 && parts[0] == zeros && parts[1] == "00" && parts[9] != "lo" {
                return true;
            }
        }
    }
    false
}

/// Classify an error string as `"network"`, `"rate"`, `"auth"`, or `"other"`.
pub fn classify_error(text: &str) -> &'static str {
    static AUTH_RE: OnceLock<Regex> = OnceLock::new();
    static RATE_RE: OnceLock<Regex> = OnceLock::new();
    static NET_RE: OnceLock<Regex> = OnceLock::new();

    let auth = AUTH_RE.get_or_init(|| {
        Regex::new(
            r"(?i)invalid_grant|token expired|unauthorized|\b401\b|invalid_client|re-authenticate|reauthorize|authentication failed|access denied|invalid credentials",
        )
        .unwrap()
    });
    let rate = RATE_RE.get_or_init(|| {
        Regex::new(
            r"(?i)ratelimitexceeded|rate limit|too many requests|\b429\b|userratelimit|quota exceeded",
        )
        .unwrap()
    });
    let net = NET_RE.get_or_init(|| {
        Regex::new(
            r"(?i)no such host|dial tcp|connection refused|network is unreachable|i/o timeout|context deadline exceeded|tls handshake timeout|connection reset|temporary failure in name resolution|server misbehaving|no route to host|eof$|unexpected eof|timeout awaiting response|remote error: tls|x509:",
        )
        .unwrap()
    });

    if auth.is_match(text) {
        return "auth";
    }
    if rate.is_match(text) {
        return "rate";
    }
    if net.is_match(text) {
        return "network";
    }
    if text.to_lowercase().contains("couldn't fetch token") {
        return "auth";
    }
    "other"
}

pub fn human_bytes(n: f64) -> String {
    let mut val = n;
    if !val.is_finite() || val <= 0.0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut i = 0;
    while val >= 1024.0 && i < UNITS.len() - 1 {
        val /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{val:.0} {}", UNITS[i])
    } else {
        format!("{val:.1} {}", UNITS[i])
    }
}

/// The last lines of a (possibly huge) text file, read from the end only, controls escaped.
pub fn tail_lines(path: &Path, max_lines: usize, max_bytes: usize) -> Vec<String> {
    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = f.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let start = size.saturating_sub(max_bytes as u64);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut data = Vec::new();
    if f.take(max_bytes as u64).read_to_end(&mut data).is_err() {
        return Vec::new();
    }
    let slice = if start > 0 {
        match data.iter().position(|&b| b == b'\n') {
            Some(pos) => &data[pos + 1..],
            None => &[],
        }
    } else {
        &data[..]
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = text.lines().collect();
    let from = lines.len().saturating_sub(max_lines);
    lines[from..]
        .iter()
        .map(|l| neutralize_controls(l, false))
        .collect()
}

/// Available disk space in bytes at `path` (via statvfs).
pub fn disk_free_bytes(path: &Path) -> io::Result<u64> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.f_bavail * st.f_frsize)
}

/// Find an executable in `$PATH` (like Python `shutil.which`).
pub fn which(name: &str) -> Option<std::path::PathBuf> {
    if name.contains('/') {
        let p = std::path::PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutralize_controls_escapes_all_dangerous_chars() {
        assert_eq!(neutralize_controls("a\x1b]52;c;xx\x07b", false), "a␛]52;c;xx␇b");
        assert_eq!(neutralize_controls("a\x7fb", false), "a␡b");
        assert_eq!(neutralize_controls("a\u{0085}b", false), "a\\x85b");
        assert_eq!(neutralize_controls("a\u{202e}b", false), "a\\u202eb");
        assert_eq!(neutralize_controls("a\nb", false), "a␊b");
        assert_eq!(neutralize_controls("a\nb", true), "a\nb");
    }

    #[test]
    fn redact_hides_tokens_and_secrets() {
        let s = r#"err {"access_token": "ya29.secret", "refresh_token":"1//abc"} mysec"#;
        let r = redact(s, &["mysec"]);
        assert!(!r.contains("ya29.secret"));
        assert!(!r.contains("1//abc"));
        assert!(!r.contains("mysec"));
    }

    #[test]
    fn classify_errors() {
        assert_eq!(classify_error("401 Unauthorized"), "auth");
        assert_eq!(classify_error("HTTP 429 Too Many Requests"), "rate");
        assert_eq!(classify_error("dial tcp: no such host"), "network");
        assert_eq!(classify_error("couldn't fetch token: bad"), "auth");
        assert_eq!(classify_error("something else"), "other");
    }
}
