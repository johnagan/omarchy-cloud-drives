//! Never-synced patterns: the global filters.txt, per-folder overrides, and matching them.

use md5::{Digest, Md5};
use regex::Regex;
use std::collections::HashSet;

pub const MAX_PATTERNS: usize = 500;
pub const MAX_PATTERN_LENGTH: usize = 300;

pub const OVERRIDE_HEADER: &str = "\
# Written by Cloud Drives: this folder's own never-synced patterns, used instead of filters.txt.
# Change them in the widget (the folder's 󰈲 action) or with `cloud-drives exclude`.
";

/// rclone's glob syntax as a regular expression over a slash-separated relative path.
pub fn glob_to_regex(mut pattern: &str) -> Result<String, String> {
    let mut out = String::with_capacity(pattern.len() * 2 + 8);
    if let Some(rest) = pattern.strip_prefix('/') {
        out.push('^');
        pattern = rest;
    } else {
        out.push_str("(^|/)");
    }

    let chars: Vec<char> = pattern.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut braces = 0usize;

    while i < n {
        let c = chars[i];
        if c == '\\' {
            if i + 1 >= n {
                return Err("a pattern can't end with \\".to_string());
            }
            out.push_str(&regex::escape(&chars[i + 1].to_string()));
            i += 2;
            continue;
        }
        if c == '*' {
            if i + 1 < n && chars[i + 1] == '*' {
                out.push_str(".*");
                i += 2;
                continue;
            }
            out.push_str("[^/]*");
        } else if c == '?' {
            out.push_str("[^/]");
        } else if c == '[' {
            let search_from = if i + 1 < n && (chars[i + 1] == '!' || chars[i + 1] == '^') {
                i + 2
            } else {
                i + 1
            };
            let end = chars
                .iter()
                .enumerate()
                .skip(search_from)
                .find_map(|(idx, &ch)| (ch == ']').then_some(idx));
            let Some(end) = end else {
                return Err("unclosed [ in pattern".to_string());
            };
            let mut body: String = chars[i + 1..end].iter().collect();
            if let Some(rest) = body.strip_prefix('!') {
                body = format!("^{rest}");
            }
            out.push('[');
            out.push_str(&body.replace('\\', "\\\\"));
            out.push(']');
            i = end + 1;
            continue;
        } else if c == '{' {
            if i + 1 < n && chars[i + 1] == '{' {
                return Err("regular expressions ({{...}}) are not supported here".to_string());
            }
            braces += 1;
            out.push('(');
        } else if c == '}' && braces > 0 {
            braces -= 1;
            out.push(')');
        } else if c == ',' && braces > 0 {
            out.push('|');
        } else {
            out.push_str(&regex::escape(&c.to_string()));
        }
        i += 1;
    }

    if braces > 0 {
        return Err("unclosed { in pattern".to_string());
    }
    out.push('$');
    Ok(out)
}

pub fn clean_pattern(value: &str) -> Result<String, String> {
    let mut text = value.trim();
    if let Some(rest) = text.strip_prefix("- ") {
        text = rest.trim();
    }
    if text.is_empty() {
        return Err("A pattern can't be empty".to_string());
    }
    if text.contains('\n') || text.contains('\r') {
        return Err("One pattern per line".to_string());
    }
    if text.starts_with("+ ") {
        return Err(
            "Only never-sync patterns can be set here; edit filters.txt for include rules"
                .to_string(),
        );
    }
    if text.chars().count() > MAX_PATTERN_LENGTH {
        return Err("That pattern is too long".to_string());
    }
    let rx = glob_to_regex(text).map_err(|e| format!("'{text}' is not a valid pattern: {e}"))?;
    Regex::new(&rx).map_err(|e| format!("'{text}' is not a valid pattern: {e}"))?;
    Ok(text.to_string())
}

pub fn clean_patterns<I, S>(values: I) -> Result<Vec<String>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for v in values {
        let p = clean_pattern(v.as_ref())?;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    if out.len() > MAX_PATTERNS {
        return Err(format!("At most {MAX_PATTERNS} patterns"));
    }
    Ok(out)
}

fn rule(line: &str) -> Option<(char, &str)> {
    let s = line.trim();
    let mut chars = s.chars();
    let sign = chars.next()?;
    let sp = chars.next()?;
    if (sign == '+' || sign == '-') && sp == ' ' {
        Some((sign, s[2..].trim()))
    } else {
        None
    }
}

pub fn excludes_of(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(('-', pat)) = rule(line)
            && !pat.is_empty()
            && !out.iter().any(|x| x == pat)
        {
            out.push(pat.to_string());
        }
    }
    out
}

/// Rules in the file the widget doesn't manage (includes, resets, flags).
pub fn other_rules(text: &str) -> usize {
    let mut n = 0;
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        match rule(s) {
            Some(('+', _)) | None => n += 1,
            _ => {}
        }
    }
    n
}

/// `text` with its exclude rules made exactly `patterns`.
pub fn with_excludes(text: &str, patterns: &[String]) -> String {
    let keep: HashSet<&str> = patterns.iter().map(String::as_str).collect();
    let mut present: HashSet<String> = HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(('-', pat)) = rule(line) {
            if !keep.contains(pat) || present.contains(pat) {
                continue;
            }
            present.insert(pat.to_string());
        }
        lines.push(line.to_string());
    }
    for p in patterns {
        if !present.contains(p) {
            lines.push(format!("- {p}"));
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn override_text(patterns: &[String]) -> String {
    let mut out = String::from(OVERRIDE_HEADER);
    for p in patterns {
        out.push_str("- ");
        out.push_str(p);
        out.push('\n');
    }
    out
}

pub fn digest(text: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone)]
pub struct Matcher {
    rules: Vec<(bool, Regex)>,
}

impl Matcher {
    pub fn new(text: &str) -> Self {
        let mut rules = Vec::new();
        for line in text.lines() {
            let s = line.trim();
            if s == "!" {
                rules.clear();
                continue;
            }
            let Some((sign, pat)) = rule(s) else {
                continue;
            };
            if pat.is_empty() {
                continue;
            }
            match glob_to_regex(pat).and_then(|rx| Regex::new(&rx).map_err(|e| e.to_string())) {
                Ok(re) => rules.push((sign == '-', re)),
                Err(_) => break,
            }
        }
        Self { rules }
    }

    fn excluded(&self, path: &str) -> bool {
        for (exclude, rx) in &self.rules {
            if rx.is_match(path) {
                return *exclude;
            }
        }
        false
    }

    /// `ignored()` for a walk that never descends into an ignored directory.
    pub fn ignored_entry(&self, rel: &str, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        if is_dir {
            self.excluded(&format!("{rel}/"))
        } else {
            self.excluded(rel)
        }
    }

    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        if self.rules.is_empty() || rel.is_empty() || rel == "." {
            return false;
        }
        let parts: Vec<&str> = rel.split('/').collect();
        for i in 1..parts.len() {
            let prefix = format!("{}/", parts[..i].join("/"));
            if self.excluded(&prefix) {
                return true;
            }
        }
        if is_dir {
            self.excluded(&format!("{rel}/"))
        } else {
            self.excluded(rel)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_matcher_work() {
        let m = Matcher::new("- *.tmp\n- .obsidian/workspace*.json\n- .Trash-*/**\n");
        assert!(m.ignored("foo.tmp", false));
        assert!(m.ignored("dir/bar.tmp", false));
        assert!(m.ignored(".obsidian/workspace.json", false));
        assert!(m.ignored(".Trash-1000/files/a.txt", false));
        assert!(!m.ignored("notes.md", false));
    }

    #[test]
    fn with_excludes_preserves_comments_and_includes() {
        let orig = "# comment\n+ important.tmp\n- *.tmp\n- *.bak\n";
        let updated = with_excludes(orig, &["*.bak".into(), "*.log".into()]);
        assert!(updated.contains("# comment"));
        assert!(updated.contains("+ important.tmp"));
        assert!(!updated.contains("- *.tmp"));
        assert!(updated.contains("- *.bak"));
        assert!(updated.contains("- *.log"));
        assert_eq!(other_rules(&updated), 1);
    }
}
