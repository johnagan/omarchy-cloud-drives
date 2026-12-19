//! The filter rules rclone syncs with: the user's rules, with excludes merged into fewer lines.

use crate::filters::digest;
use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

const HEADER_PREFIX: &str = "# Compiled by Cloud Drives from rules with md5 ";
const HEADER_SUFFIX: &str = ": the same rules in fewer lines, for rclone.\n\
# Edit filters.txt or the folder's own list instead: this file is rewritten from them.\n";

const MAX_LINE_BYTES: usize = 16 * 1024;

struct Group {
    anchor: String,
    tail: String,
    line: String,
    stems: Vec<String>,
}

impl Group {
    fn new(anchor: String, tail: String, line: String) -> Self {
        Self {
            anchor,
            tail,
            line,
            stems: Vec::new(),
        }
    }

    fn push(&mut self, stem: String) {
        if !self.stems.contains(&stem) {
            self.stems.push(stem);
        }
    }

    fn lines(&self) -> Vec<String> {
        if self.stems.len() == 1 {
            return vec![self.line.clone()];
        }
        let mut chunks: Vec<Vec<&str>> = vec![Vec::new()];
        let mut size = 0usize;
        for stem in &self.stems {
            let n = stem.len() + 1;
            if !chunks.last().unwrap().is_empty() && size + n > MAX_LINE_BYTES {
                chunks.push(Vec::new());
                size = 0;
            }
            chunks.last_mut().unwrap().push(stem.as_str());
            size += n;
        }
        chunks
            .into_iter()
            .map(|stems| format!("- {}{{{}}}{}", self.anchor, stems.join(","), self.tail))
            .collect()
    }
}

enum OutItem {
    Line(String),
    GroupIdx(usize),
}

fn is_contextual(c: char) -> bool {
    matches!(c, '\\' | '[' | ']' | '{' | '}' | ',')
}

fn shape(raw_glob: &str) -> Option<(String, String, String)> {
    if raw_glob == "*" {
        return None;
    }
    let glob = if raw_glob.ends_with('/') {
        format!("{raw_glob}**")
    } else {
        raw_glob.to_string()
    };
    let (anchor, body) = if let Some(rest) = glob.strip_prefix('/') {
        ("/".to_string(), rest)
    } else {
        (String::new(), glob.as_str())
    };
    let (tail, stem) = if let Some(rest) = body.strip_suffix("/**") {
        ("/**".to_string(), rest)
    } else {
        (String::new(), body)
    };
    if stem.is_empty() || stem.contains("**") || stem.chars().any(is_contextual) {
        return None;
    }
    Some((anchor, stem.to_string(), tail))
}

pub fn compile_rules(text: &str) -> String {
    static EXCLUDE_RE: OnceLock<Regex> = OnceLock::new();
    let exclude_re = EXCLUDE_RE.get_or_init(|| Regex::new(r"^[ \t]*- (\S(?:.*\S)?)[ \t]*$").unwrap());

    let mut out: Vec<OutItem> = Vec::new();
    let mut group_store: Vec<Group> = Vec::new();
    let mut active_groups: HashMap<(String, String), usize> = HashMap::new();

    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let s = line.trim_matches(|c| c == ' ' || c == '\t');
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        let m = exclude_re.captures(line);
        let shaped = m.as_ref().and_then(|caps| shape(&caps[1]));
        let Some((anchor, stem, tail)) = shaped else {
            if m.is_none() {
                active_groups.clear();
            }
            out.push(OutItem::Line(line.to_string()));
            continue;
        };
        let key = (anchor.clone(), tail.clone());
        let idx = match active_groups.get(&key).copied() {
            Some(i) => i,
            None => {
                let i = group_store.len();
                group_store.push(Group::new(anchor, tail, line.to_string()));
                active_groups.insert(key, i);
                out.push(OutItem::GroupIdx(i));
                i
            }
        };
        group_store[idx].push(stem);
    }

    let mut result = format!("{HEADER_PREFIX}{}{HEADER_SUFFIX}", digest(text));
    for item in out {
        match item {
            OutItem::Line(l) => {
                result.push_str(&l);
                result.push('\n');
            }
            OutItem::GroupIdx(i) => {
                for l in group_store[i].lines() {
                    result.push_str(&l);
                    result.push('\n');
                }
            }
        }
    }
    result
}

pub fn compiled_digest(text: &str) -> String {
    let Some(rest) = text.strip_prefix(HEADER_PREFIX) else {
        return String::new();
    };
    if rest.len() >= 32 && rest.as_bytes()[..32].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        rest[..32].to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_simple_excludes() {
        let src = "# header\n- *.tmp\n- *.swp\n- .DS_Store\n";
        let compiled = compile_rules(src);
        assert_eq!(compiled_digest(&compiled), digest(src));
        assert!(compiled.contains("- {*.tmp,*.swp,.DS_Store}\n"));
    }

    #[test]
    fn does_not_cross_include_rules() {
        let src = "- *.tmp\n+ keep.tmp\n- *.bak\n";
        let compiled = compile_rules(src);
        assert!(compiled.contains("- *.tmp\n+ keep.tmp\n- *.bak\n"));
    }
}
