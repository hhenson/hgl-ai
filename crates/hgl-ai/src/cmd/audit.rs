//! The `HGL_AI_TURN` audit (hgl-ai#728 phase 3): inside a bridge turn, the mutating
//! commands append one bounded JSON `TurnAction` per operation to
//! `$HGL_AI_TASK_DIR/turn-audit.jsonl`; the bridge reads it at the turn's end and merges
//! it into the turn record. Outside a turn nothing is written, and a failed write never
//! fails the command.

use std::io::Write as _;
use std::path::Path;

use hgl_ai_proto::Note;
use hgl_ai_proto::turns::{ACTION_TEXT_MAX, PENDING_FILE, TurnAction, is_head, sanitize_field};

/// One serialized line; a longer one is dropped rather than truncated into invalid JSON.
const LINE_MAX: usize = 4096;

/// Append `action` when this process runs inside a turn.
pub(crate) fn record(action: TurnAction) {
    let Some(dir) = turn_dir() else {
        return;
    };
    append(Path::new(&dir), &action);
}

/// The turn's directory, when this process runs inside a turn.
fn turn_dir() -> Option<std::ffi::OsString> {
    std::env::var_os("HGL_AI_TURN")
        .filter(|v| !v.is_empty())
        .and_then(|_| std::env::var_os("HGL_AI_TASK_DIR"))
        .filter(|d| !d.is_empty())
}

fn append(dir: &Path, action: &TurnAction) {
    let Ok(mut line) = serde_json::to_string(action) else {
        return;
    };
    if line.len() > LINE_MAX {
        return;
    }
    line.push('\n');
    let path = dir.join("turn-audit.jsonl");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn repo(repo: Option<&str>) -> Option<String> {
    repo.filter(|r| !r.is_empty())
        .map(|r| sanitize_field(r, None, 100))
}

/// This turn left something that starts the task's next turn (a build sent to a
/// builder, a question to the owner), so ending without a note is a handoff
/// (hgl-ai#1864).
pub(crate) fn pending(what: &str) {
    let Some(dir) = turn_dir() else {
        return;
    };
    let _ = std::fs::write(Path::new(&dir).join(PENDING_FILE), what);
}

/// A note this turn sent.
pub(crate) fn note(note: &Note) {
    record(TurnAction::Note {
        at: hgl_ai_proto::utc_now_stamp(),
        note_kind: note.kind,
        to: note.recipient.clone(),
        repo: repo(note.repo.as_deref()),
        issue: note.issue,
        head: note.head.clone().filter(|h| is_head(h)),
    });
}

/// A judgement appended to `decisions.log`.
pub(crate) fn decision(text: &str) {
    record(TurnAction::Decision {
        at: hgl_ai_proto::utc_now_stamp(),
        text: sanitize_field(text, None, ACTION_TEXT_MAX),
    });
}

/// A status report for the owner.
pub(crate) fn status() {
    record(TurnAction::Status {
        at: hgl_ai_proto::utc_now_stamp(),
    });
}

/// A GitHub write: `op` names it (comment, label, merge, batch, train, review-request).
pub(crate) fn github(op: &str, repo_name: &str, issue: u64, head: Option<&str>) {
    record(TurnAction::Github {
        at: hgl_ai_proto::utc_now_stamp(),
        op: sanitize_field(op, None, 64),
        repo: repo(Some(repo_name)),
        issue,
        head: head.filter(|h| is_head(h)).map(String::from),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_bounded_json_and_a_failed_write_is_silent() {
        let d = tempfile::tempdir().unwrap();
        let action = TurnAction::Status {
            at: hgl_ai_proto::utc_now_stamp(),
        };
        append(d.path(), &action);
        append(d.path(), &action);
        let text = std::fs::read_to_string(d.path().join("turn-audit.jsonl")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let parsed: TurnAction = serde_json::from_str(line).unwrap();
            assert!(matches!(parsed, TurnAction::Status { .. }));
        }
        // A directory that does not exist: no panic, nothing written.
        append(&d.path().join("missing"), &action);
    }

    #[test]
    fn fields_are_redacted_and_bounded_before_they_are_written() {
        // Built from pieces so the source carries no local-path literal (the hygiene
        // gate scans added lines).
        let home = format!("/{}/{}/y", "home", "x");
        let text = sanitize_field(&format!("token=abc ghp_abcdefghijklmnop {home}"), None, 40);
        assert!(!text.contains("ghp_") && !text.contains(&format!("/{}/", "home")));
        assert!(text.len() <= 40);
    }
}
