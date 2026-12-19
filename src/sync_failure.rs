//! What a failed sync means, read from bisync's error and output, with no side effects.

use crate::{bisync, util};

#[derive(Debug, Clone)]
pub struct Run {
    pub remote: String,
    pub path: String,
    pub initialized: bool,
    pub resync_reason: String,
    pub was_resync: bool,
    pub recovery_attempted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Attention,
    Lock,
    Changed,
    Repair,
    Retry,
}

#[derive(Debug, Clone)]
pub struct Diagnosis {
    pub action: Action,
    pub detail: String,
    pub transient: String,
    pub changed: Option<String>,
    pub kind: String,
    pub code: String,
    pub message: String,
    pub repair_after: bool,
    pub quick: bool,
}

pub fn transient_failure(text: &str) -> String {
    let critical: Vec<&str> = text
        .lines()
        .filter(|l| l.to_lowercase().contains("critical error"))
        .collect();
    if critical.is_empty() {
        return String::new();
    }
    let kind = util::classify_error(&critical.join("\n"));
    if kind == "rate" || kind == "network" {
        kind.to_string()
    } else {
        String::new()
    }
}

pub fn changed_file(err: &str, text: &str) -> Option<String> {
    let last = bisync::drop_retried(text);
    let mut changed = bisync::changed_under_sync(&last, err);
    let mut other = bisync::other_sync_error(&last, err);
    if changed.is_none() && other.is_empty() {
        changed = bisync::changed_under_sync(text, err);
        other = bisync::other_sync_error(text, err);
    }
    if other.is_empty() { changed } else { None }
}

pub fn diagnose(err: &str, text: &str, run: &Run) -> Diagnosis {
    let combined = format!("{err}\n{text}");
    let critical = combined
        .lines()
        .find(|line| line.to_lowercase().contains("critical error:"))
        .unwrap_or("");
    let detail_src = if !critical.is_empty() {
        critical
    } else if !err.is_empty() {
        err
    } else {
        text
    };
    let detail = util::clean_error(detail_src, 300);

    let tail_start = text.len().saturating_sub(6000);
    let tail = &text[text.ceil_char_boundary(tail_start)..];
    let blob = format!("{err}\n{critical}\n{tail}").to_lowercase();
    let transient = transient_failure(&blob);
    let changed = changed_file(err, text);
    let repairing = !run.resync_reason.is_empty() || !run.initialized;

    let base = Diagnosis {
        action: Action::Retry,
        detail: detail.clone(),
        transient: transient.clone(),
        changed: changed.clone(),
        kind: String::new(),
        code: String::new(),
        message: String::new(),
        repair_after: false,
        quick: false,
    };

    if blob.contains("run with --force")
        || blob.contains("too many deletes")
        || blob.contains("safety abort")
    {
        let tail_msg = if repairing {
            "Check both copies, then choose Resync (restores, never deletes)."
        } else {
            "Check both copies, then choose Sync anyway (applies it) or Resync (restores, never deletes)."
        };
        return Diagnosis {
            action: Action::Attention,
            code: "safety".to_string(),
            message: format!(
                "Safety stop: most files changed or were deleted on one side. {tail_msg}"
            ),
            ..base
        };
    }

    if blob.contains("cannot sync to an empty directory") {
        let extra = if repairing {
            ""
        } else {
            " Sync anyway would empty the other side too."
        };
        return Diagnosis {
            action: Action::Attention,
            code: "empty".to_string(),
            message: format!(
                "One side is empty, so nothing was synced. Resync restores files to the empty side.{extra}"
            ),
            ..base
        };
    }

    if blob.contains("file name too long") {
        return Diagnosis {
            action: Action::Attention,
            code: "too_long".to_string(),
            message: "The paths are too long for bisync's state files. Keep a folder higher up, or use a shorter local path.".to_string(),
            ..base
        };
    }

    if blob.contains("prior lock file found") {
        return Diagnosis {
            action: Action::Lock,
            message: "Waiting for a previous sync to release its lock".to_string(),
            ..base
        };
    }

    if blob.contains("directory not found")
        && !run.path.is_empty()
        && blob.contains(&run.remote.to_lowercase())
    {
        return Diagnosis {
            action: Action::Attention,
            code: "remote_missing".to_string(),
            message: format!(
                "The cloud folder '{}' was not found. It may have been moved or deleted.",
                run.path
            ),
            ..base
        };
    }

    let kind = if !transient.is_empty() {
        transient.clone()
    } else {
        util::classify_error(&blob).to_string()
    };

    if kind == "auth" {
        return Diagnosis {
            action: Action::Attention,
            code: "auth".to_string(),
            message: "Sign-in expired or was revoked. Reconnect this account.".to_string(),
            kind,
            repair_after: blob.contains("must run --resync"),
            ..base
        };
    }

    let retried_elsewhere = kind == "network" || kind == "rate";
    if !retried_elsewhere && changed.is_some() {
        return Diagnosis {
            action: Action::Changed,
            kind,
            ..base
        };
    }

    if !retried_elsewhere
        && (run.was_resync
            || blob.contains("must run --resync")
            || blob.contains("cannot find prior")
            || blob.contains("path1 and path2 are out of sync")
            || blob.contains("md5 hash not found"))
    {
        if run.was_resync || run.recovery_attempted {
            return Diagnosis {
                action: Action::Attention,
                code: "resync_failed".to_string(),
                message: format!(
                    "Could not repair the sync state: {detail}. Check both copies, then choose Resync to try again. Nothing will be deleted."
                ),
                kind,
                ..base
            };
        }
        return Diagnosis {
            action: Action::Repair,
            kind,
            ..base
        };
    }

    Diagnosis {
        action: Action::Retry,
        kind,
        quick: blob.contains("retryable") || blob.contains("please try again"),
        ..base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_run() -> Run {
        Run {
            remote: "Drive".into(),
            path: "Notes".into(),
            initialized: true,
            resync_reason: String::new(),
            was_resync: false,
            recovery_attempted: false,
        }
    }

    #[test]
    fn diagnoses_safety_stop_and_auth_and_changed() {
        let d1 = diagnose("too many deletes, run with --force", "", &sample_run());
        assert_eq!(d1.action, Action::Attention);
        assert_eq!(d1.code, "safety");

        let d2 = diagnose("401 Unauthorized: invalid_grant", "", &sample_run());
        assert_eq!(d2.action, Action::Attention);
        assert_eq!(d2.code, "auth");

        let d3 = diagnose(
            "Bisync aborted",
            "2026/01/01 12:00:00 ERROR : notes.md: corrupted on transfer: sizes differ\n",
            &sample_run(),
        );
        assert_eq!(d3.action, Action::Changed);
        assert_eq!(d3.changed.as_deref(), Some("notes.md"));
    }
}
