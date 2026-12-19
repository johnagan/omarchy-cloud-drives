//! Parsing rclone bisync errors and safely repairing/recording bisync listings.

use crate::config::write_bytes_atomic_with;
use chrono::DateTime;
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

fn error_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^[\d/:. ]*ERROR\s*:\s*(.*)$").unwrap())
}

fn changed_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)^(\S.*?): (?:Failed to copy: (?:(?:[^:"\n]|"[^"\n]*")+: )*)?(?:corrupted on transfer|can't copy - source file is being updated)(?:$|:| \()"#,
        )
        .unwrap()
    })
}

fn changed_cause_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)^Bisync critical error: (?:(?:[^:"\n]|"[^"\n]*")+: )*(?:corrupted on transfer|can't copy - source file is being updated)(?:$|:| \()"#,
        )
        .unwrap()
    })
}

fn io_errors_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|: )not deleting (?:files|directories) as there were IO errors$").unwrap()
    })
}

fn partial_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.[0-9a-f]{8}\.partial$").unwrap())
}

fn queue_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[\d/:. ]*INFO\s*: - Path[12] +Do queued copies to +- Path[12]$").unwrap()
    })
}

fn retry_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\d/:. ]*NOTICE\s*: copy[12]to[12]: Received error: ").unwrap())
}

fn retry_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r" - retrying as --resilient is set\. Retry \d+/\d+$").unwrap()
    })
}

fn log_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[\d/:. ]*(?:DEBUG|INFO|NOTICE|WARNING|ERROR|CRITICAL|ALERT|EMERGENCY)\s*:")
            .unwrap()
    })
}

fn retry_notice_end(lines: &[&str], i: usize) -> Option<usize> {
    if !retry_start_re().is_match(lines[i]) {
        return None;
    }
    for (j, line) in lines.iter().enumerate().skip(i) {
        let bare = line.trim_end_matches(['\r', '\n']);
        if j > i && log_line_re().is_match(bare) {
            return None;
        }
        if retry_end_re().is_match(bare) {
            return Some(j);
        }
    }
    None
}

/// Remove retried copy attempts from bisync output so errors fixed on retry don't mislead diagnosis.
pub fn drop_retried(text: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    let mut start = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        if let Some(end) = retry_notice_end(&lines, i) {
            kept.truncate(start);
            start = kept.len();
            i = end + 1;
            continue;
        }
        kept.push(lines[i]);
        if queue_re().is_match(lines[i].trim_end_matches(['\r', '\n'])) {
            start = kept.len();
        }
        i += 1;
    }
    kept.concat()
}

pub fn sync_errors(text: &str, err: &str) -> Vec<String> {
    let mut out: Vec<String> = err
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    for caps in error_line_re().captures_iter(text) {
        out.push(caps[1].trim().to_string());
    }
    out
}

fn match_changed_file(e: &str) -> Option<String> {
    if e.starts_with("Bisync critical error: ") {
        return None;
    }
    let caps = changed_file_re().captures(e)?;
    let name = caps[1].trim();
    if name.contains(": Failed to copy: ") {
        return None;
    }
    Some(partial_suffix_re().replace(name, "").into_owned())
}

pub fn changed_under_sync(text: &str, err: &str) -> Option<String> {
    let errors = sync_errors(text, err);
    for e in &errors {
        if let Some(name) = match_changed_file(e) {
            return Some(name);
        }
    }
    if errors.iter().any(|e| changed_cause_re().is_match(e)) {
        Some(String::new())
    } else {
        None
    }
}

pub fn other_sync_error(text: &str, err: &str) -> String {
    for e in sync_errors(text, err) {
        if match_changed_file(&e).is_some()
            || changed_cause_re().is_match(&e)
            || io_errors_re().is_match(&e)
            || e.to_lowercase().starts_with("bisync aborted")
        {
            continue;
        }
        return e;
    }
    String::new()
}

fn pairs(workdir: &Path, suffix: &str) -> HashMap<String, (PathBuf, PathBuf)> {
    let mut found = HashMap::new();
    let p1_sfx = format!(".path1{suffix}");
    let Ok(rd) = fs::read_dir(workdir) else {
        return found;
    };
    for entry in rd.flatten() {
        let name_os = entry.file_name();
        let fname = name_os.to_string_lossy();
        if let Some(stem) = fname.strip_suffix(&p1_sfx) {
            let p1 = entry.path();
            let p2 = workdir.join(format!("{stem}.path2{suffix}"));
            if p2.is_file() {
                found.insert(stem.to_string(), (p1, p2));
            }
        }
    }
    found
}

fn mtime_ns(p: &Path) -> Option<i128> {
    let m = fs::metadata(p).ok()?;
    Some((m.mtime() as i128) * 1_000_000_000 + (m.mtime_nsec() as i128))
}

/// Restore `*.lst-err` back to `*.lst` if an aborted sync left newer `*.lst-new` behind.
pub fn restore_listings(workdir: &Path) -> bool {
    if !pairs(workdir, ".lst").is_empty() {
        return false;
    }
    let aside = pairs(workdir, ".lst-err");
    if aside.len() != 1 {
        return false;
    }
    let (name, (e1, e2)) = aside.into_iter().next().unwrap();
    let began = pairs(workdir, ".lst-new");
    let Some((b1, b2)) = began.get(&name) else {
        return false;
    };
    let (Some(me1), Some(me2), Some(mb1), Some(mb2)) =
        (mtime_ns(&e1), mtime_ns(&e2), mtime_ns(b1), mtime_ns(b2))
    else {
        return false;
    };
    if me1.max(me2) >= mb1.min(mb2) {
        return false;
    }
    for err in [e1, e2] {
        let fname = err.file_name().unwrap().to_string_lossy();
        let target = err.with_file_name(fname.strip_suffix("-err").unwrap());
        if fs::rename(&err, &target).is_err() {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub size: i64,
    pub mtime_ns: i128,
}

fn line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^(\S) +(-?\d+) (\S+) (\S+) (\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)\.(\d{9})([+-]\d{4}) (".+")$"#,
        )
        .unwrap()
    })
}

fn go_unquote(quoted: &str) -> Result<String, ()> {
    if quoted.len() < 2 || !quoted.starts_with('"') || !quoted.ends_with('"') {
        return Err(());
    }
    let s = &quoted[1..quoted.len() - 1];
    if !s.contains('\\') {
        return Ok(s.to_string());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            return Err(());
        }
        let k = bytes[i + 1];
        match k {
            b'a' => { out.push(7); i += 2; }
            b'b' => { out.push(8); i += 2; }
            b'f' => { out.push(12); i += 2; }
            b'n' => { out.push(10); i += 2; }
            b'r' => { out.push(13); i += 2; }
            b't' => { out.push(9); i += 2; }
            b'v' => { out.push(11); i += 2; }
            b'\\' => { out.push(b'\\'); i += 2; }
            b'\'' => { out.push(b'\''); i += 2; }
            b'"' => { out.push(b'"'); i += 2; }
            b'x' => {
                if i + 4 > bytes.len() { return Err(()); }
                let hex_s = std::str::from_utf8(&bytes[i + 2..i + 4]).map_err(|_| ())?;
                out.push(u8::from_str_radix(hex_s, 16).map_err(|_| ())?);
                i += 4;
            }
            b'u' | b'U' => {
                let n = if k == b'u' { 4 } else { 8 };
                if i + 2 + n > bytes.len() { return Err(()); }
                let hex_s = std::str::from_utf8(&bytes[i + 2..i + 2 + n]).map_err(|_| ())?;
                let code = u32::from_str_radix(hex_s, 16).map_err(|_| ())?;
                let ch = char::from_u32(code).ok_or(())?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                i += 2 + n;
            }
            b'0'..=b'7' => {
                if i + 4 > bytes.len() { return Err(()); }
                let oct_s = std::str::from_utf8(&bytes[i + 1..i + 4]).map_err(|_| ())?;
                out.push(u8::from_str_radix(oct_s, 8).map_err(|_| ())?);
                i += 4;
            }
            _ => return Err(()),
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

struct Listing {
    head: Vec<String>,
    /// Preserves insertion order while allowing O(1) lookup/update.
    order: Vec<String>,
    lines: HashMap<String, String>,
    other: Vec<String>,
}

impl Listing {
    fn read(path: &Path) -> std::io::Result<Self> {
        let raw = fs::read_to_string(path)?;
        let mut head = Vec::new();
        let mut order = Vec::new();
        let mut lines = HashMap::new();
        let mut other = Vec::new();
        for line in raw.lines() {
            if line.starts_with('#') {
                head.push(line.to_string());
            } else if let Some(idx) = line.find(" \"") {
                let key = line[idx + 1..].to_string();
                if !lines.contains_key(&key) {
                    order.push(key.clone());
                }
                lines.insert(key, line.to_string());
            } else if !line.is_empty() {
                other.push(line.to_string());
            }
        }
        Ok(Self {
            head,
            order,
            lines,
            other,
        })
    }

    fn set(&mut self, key: String, val: String) {
        if !self.lines.contains_key(&key) {
            self.order.push(key.clone());
        }
        self.lines.insert(key, val);
    }

    fn write_preserving_mtime(&self, path: &Path) -> std::io::Result<()> {
        let meta = fs::metadata(path)?;
        let atime = libc::timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec(),
        };
        let mtime = libc::timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec(),
        };
        let mut text = String::new();
        for h in &self.head {
            text.push_str(h);
            text.push('\n');
        }
        for k in &self.order {
            if let Some(v) = self.lines.get(k) {
                text.push_str(v);
                text.push('\n');
            }
        }
        for o in &self.other {
            text.push_str(o);
            text.push('\n');
        }
        write_bytes_atomic_with(path, text.as_bytes(), false, Some((atime, mtime)))
    }
}

fn parse_entry(text: Option<&String>) -> Option<Entry> {
    let caps = line_re().captures(text?.as_str())?;
    if &caps[1] == "d" {
        return None;
    }
    let size: i64 = caps[2].parse().ok()?;
    let dt_str = format!("{}{}", &caps[5], &caps[7]);
    let dt = DateTime::parse_from_str(&dt_str, "%Y-%m-%dT%H:%M:%S%z").ok()?;
    let nanos: i128 = caps[6].parse().ok()?;
    Some(Entry {
        size,
        mtime_ns: (dt.timestamp() as i128) * 1_000_000_000 + nanos,
    })
}

fn listing_line(q: &str, entry_line: &str) -> Option<String> {
    let caps = line_re().captures(entry_line)?;
    let size: i64 = caps[2].parse().ok()?;
    Some(format!(
        "- {:8} - - {}.{}{}{} {}",
        size,
        &caps[5],
        &caps[6],
        &caps[7],
        "",
        q
    ))
}

fn file_events(output: &str) -> HashMap<String, Vec<String>> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?m)^[\d/:. ]*INFO +: (.+): (Copied|Moved|Deleted|Removing failed copy)(?: \([A-Za-z ,-]+\))?$",
        )
        .unwrap()
    });
    let mut events: HashMap<String, Vec<String>> = HashMap::new();
    for caps in re.captures_iter(output) {
        let what = caps[2].to_string();
        let name = if what == "Removing failed copy" {
            partial_suffix_re().replace(&caps[1], "").into_owned()
        } else {
            caps[1].to_string()
        };
        events.entry(name).or_default().push(what);
    }
    events
}

fn ends_copied(events: &[String], replaced: bool) -> bool {
    let mut backed_up = !replaced;
    let mut copied = false;
    for (k, what) in events.iter().enumerate() {
        match what.as_str() {
            "Moved" => backed_up = true,
            "Copied" if backed_up => copied = true,
            "Copied" if events.get(k + 1).map(String::as_str) == Some("Deleted") => {
                backed_up = true;
            }
            "Removing failed copy" => copied = false,
            _ => {}
        }
    }
    copied
}

fn has_escaped_line_break(q: &str) -> bool {
    let bytes = q.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let mut count = 0;
            while i + count < bytes.len() && bytes[i + count] == b'\\' {
                count += 1;
            }
            if count % 2 == 1
                && i + count < bytes.len()
                && (bytes[i + count] == b'n' || bytes[i + count] == b'r')
            {
                return true;
            }
            i += count;
        } else {
            i += 1;
        }
    }
    false
}

fn has_event_in_name(q: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r": (?:Copied|Moved|Deleted|Removing failed copy)").unwrap())
        .is_match(q)
}

fn fold_name(name: &str) -> String {
    name.nfc().collect::<String>().to_lowercase()
}

/// Write into the listings what a stopped sync had already copied, preventing false conflicts.
pub fn record_copies(workdir: &Path, output: &str) -> Vec<String> {
    let current = pairs(workdir, ".lst");
    let began = pairs(workdir, ".lst-new");
    let shared: Vec<String> = current
        .keys()
        .filter(|k| began.contains_key(*k))
        .cloned()
        .collect();
    if shared.len() != 1 {
        return Vec::new();
    }
    let name = &shared[0];
    let (l1_path, l2_path) = &current[name];
    let (n1_path, n2_path) = &began[name];
    let (Some(ml1), Some(ml2), Some(mn1), Some(mn2)) = (
        mtime_ns(l1_path),
        mtime_ns(l2_path),
        mtime_ns(n1_path),
        mtime_ns(n2_path),
    ) else {
        return Vec::new();
    };
    if mn1.max(mn2) <= ml1.max(ml2) {
        return Vec::new();
    }
    let events = file_events(output);
    if events.is_empty() {
        return Vec::new();
    }
    let (Ok(mut l1), Ok(mut l2), Ok(mut n1), Ok(mut n2)) = (
        Listing::read(l1_path),
        Listing::read(l2_path),
        Listing::read(n1_path),
        Listing::read(n2_path),
    ) else {
        return Vec::new();
    };

    if n1
        .lines
        .keys()
        .chain(n2.lines.keys())
        .any(|q| has_escaped_line_break(q) || has_event_in_name(q))
    {
        return Vec::new();
    }

    let build_forms = |a: &Listing, b: &Listing| -> HashMap<String, HashSet<String>> {
        let mut m: HashMap<String, HashSet<String>> = HashMap::new();
        for k in a.lines.keys().chain(b.lines.keys()) {
            if let Ok(unq) = go_unquote(k) {
                m.entry(fold_name(&unq)).or_default().insert(k.clone());
            }
        }
        m
    };
    let forms_local = build_forms(&l2, &n2);
    let forms_cloud = build_forms(&l1, &n1);

    let all_keys: BTreeMap<String, ()> = n1
        .lines
        .keys()
        .chain(n2.lines.keys())
        .map(|k| (k.clone(), ()))
        .collect();

    let mut done = Vec::new();
    for q in all_keys.into_keys() {
        let Ok(fname) = go_unquote(&q) else { continue };
        let Some(evs) = events.get(&fname) else {
            continue;
        };
        let now1 = parse_entry(n1.lines.get(&q));
        let now2 = parse_entry(n2.lines.get(&q));
        let cloud_changed = now1 != parse_entry(l1.lines.get(&q));
        let local_changed = now2 != parse_entry(l2.lines.get(&q));
        if cloud_changed == local_changed {
            continue;
        }
        if !ends_copied(evs, cloud_changed && now2.is_some()) {
            continue;
        }
        if (if cloud_changed { &now1 } else { &now2 }).is_none() {
            continue;
        }
        let target_forms = if cloud_changed {
            &forms_local
        } else {
            &forms_cloud
        };
        if let Some(held) = target_forms.get(&fold_name(&fname))
            && !held.contains(&q)
        {
            continue;
        }
        let src_line = if cloud_changed {
            &n1.lines[&q]
        } else {
            &n2.lines[&q]
        };
        let Some(new_line) = listing_line(&q, src_line) else {
            continue;
        };
        l1.set(q.clone(), new_line.clone());
        l2.set(q.clone(), new_line.clone());
        n1.set(q.clone(), new_line.clone());
        n2.set(q.clone(), new_line);
        done.push(fname);
    }

    if !done.is_empty() {
        let _ = l1.write_preserving_mtime(l1_path);
        let _ = l2.write_preserving_mtime(l2_path);
        let _ = n1.write_preserving_mtime(n1_path);
        let _ = n2.write_preserving_mtime(n2_path);
    }
    done
}
