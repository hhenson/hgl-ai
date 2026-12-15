//! The turn record a captured turn publishes at its end (hgl-ai#728): the triggers, the
//! actions (from the runtime stream, the CLI audit and the bridge), the closing summary,
//! the thinking summary the runtime exposed (phase 4), the outcome and the runbook
//! revision.
//!
//! Every field is allowlisted, redacted and bounded before it is published; the console
//! redacts again before it serves one. A publish failure is logged and never fails the
//! turn.

use std::io::Read as _;
use std::path::Path;
use std::time::Instant;

use hgl_ai_config::{Config, Resolved, SeatConfig, native_family};
use hgl_ai_proto::Note;
use hgl_ai_proto::turns::{
    ACTION_MAX, PENDING_FILE, RECORD_VERSION, TRIGGER_MAX, TurnAction, TurnRecord, TurnRunbook,
    TurnTarget, TurnThinking, TurnTrigger,
};

use hgl_ai_bridge::adapter::capture::Captured;
use hgl_ai_bridge::turn::{Outcome, Target};

/// The CLI audit file in the turn's directory, at most this many bytes read.
const AUDIT_MAX_BYTES: u64 = 256 << 10;
/// One audit line longer than this is ignored.
const AUDIT_LINE_MAX: usize = 4096;

/// The mutable state a turn fills while it runs.
pub(crate) struct Draft {
    pub record: TurnRecord,
    started: Instant,
    /// This seat's turns are captured (roles controller, architect and triage, plus
    /// `[turns] seats`).
    pub(crate) capture: bool,
    /// The revision the prompt was built under; absent on other roles and before it.
    pub runbook: Option<TurnRunbook>,
    /// A controller turn: the newest failed and soft-limit events it carried, to record
    /// once the turn completes cleanly (hgl-ai#1023, hgl-ai#1670).
    pub failed_cursor: Option<(u64, chrono::DateTime<chrono::Utc>)>,
    pub soft_limit_cursor: Option<(u64, chrono::DateTime<chrono::Utc>)>,
    /// The turn's directory, replaced with `$TASK` in every field.
    pub task_dir: Option<String>,
    /// Local completion state, never part of the published turn record.
    pub audit_tree: Option<hgl_ai_bus::power::DisplacedTree>,
    /// CLI audit actions, merged at the end.
    audit: Vec<TurnAction>,
    /// What the runtime stream yielded.
    captured: Captured,
}

impl Draft {
    pub fn new(
        cfg: &Config,
        seat: &SeatConfig,
        target: &Target,
        notes: &[(u64, u64, Note)],
        id: String,
    ) -> Self {
        // The primary binding names the runtime/model even when prep fails before the
        // seat's chosen binding resolves; a resolved one replaces it later.
        let resolved = cfg.resolve(&seat.binding).ok();
        let runtime = resolved
            .as_ref()
            .map_or(seat.binding.runtime, |r| r.runtime);
        let family = resolved
            .as_ref()
            .map_or_else(|| native_family(runtime), |r| r.family);
        let model = resolved
            .as_ref()
            .map(|r| r.model.clone())
            .or_else(|| seat.binding.model.clone())
            .unwrap_or_default();
        let now = hgl_ai_proto::utc_now_stamp();
        let trigger = notes
            .iter()
            .take(TRIGGER_MAX)
            .map(|(seq, delivery, n)| TurnTrigger {
                seq: *seq,
                delivery: *delivery,
                kind: n.kind,
                from: n.sender.clone(),
                to: n.recipient.clone(),
                repo: n.repo.clone(),
                issue: n.issue,
                at: n.created_at.clone(),
                preview: n.body.lines().next().unwrap_or("").to_string(),
            })
            .collect();
        let target = match target {
            Target::Inbox => TurnTarget::Inbox,
            Target::Tree { task, review } => TurnTarget::Tree {
                repo: task.repo.clone(),
                issue: task.issue,
                review: *review,
            },
        };
        Draft {
            record: TurnRecord {
                v: RECORD_VERSION,
                id,
                host: cfg.host.clone(),
                seat: seat.name.clone(),
                role: seat.role,
                runtime,
                family,
                model,
                effort: resolved.as_ref().and_then(|r| r.effort.clone()),
                target,
                started_at: now.clone(),
                ended_at: now,
                duration_ms: 0,
                outcome: "running".into(),
                trigger,
                actions: Vec::new(),
                summary: None,
                error: None,
                thinking: None,
                runbook: None,
                files_changed: 0,
            },
            started: Instant::now(),
            capture: cfg.turns.captures(&seat.name, seat.role),
            runbook: None,
            failed_cursor: None,
            soft_limit_cursor: None,
            task_dir: None,
            audit_tree: None,
            audit: Vec::new(),
            captured: Captured::default(),
        }
    }

    pub fn set_binding(&mut self, r: &Resolved) {
        self.record.runtime = r.runtime;
        self.record.family = r.family;
        self.record.model.clone_from(&r.model);
        self.record.effort.clone_from(&r.effort);
    }

    pub fn set_runbook(&mut self, revision: u64) {
        self.runbook = Some(TurnRunbook::new(revision));
    }

    pub fn set_task_dir(&mut self, dir: &Path) {
        self.task_dir = Some(dir.to_string_lossy().into_owned());
    }

    pub fn set_captured(&mut self, captured: Captured) {
        if self.capture {
            // Every captured turn says what it had: the runtime's thinking text, or the
            // honest `none` the console shows as not exposed.
            let thinking = match &captured.thinking {
                Some(t) => TurnThinking {
                    kind: t.kind.to_string(),
                    runtime: self.record.runtime,
                    text: t.text.clone(),
                    truncated: t.truncated,
                },
                None => TurnThinking {
                    kind: "none".into(),
                    runtime: self.record.runtime,
                    text: String::new(),
                    truncated: false,
                },
            };
            self.record.thinking = Some(thinking);
        }
        self.captured = captured;
        self.record.summary.clone_from(&self.captured.summary);
        self.record.actions.clone_from(&self.captured.actions);
    }

    pub fn add_audit(&mut self, actions: Vec<TurnAction>) {
        self.audit = actions;
    }

    /// Close the record: outcome, end time, the merged actions, redaction and the cap.
    pub fn finish(&mut self, outcome: &Outcome) {
        let (name, error) = outcome_parts(outcome);
        self.record.outcome = name.into();
        self.record.error = error;
        self.record.ended_at = hgl_ai_proto::utc_now_stamp();
        self.record.duration_ms =
            u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut actions = std::mem::take(&mut self.audit);
        if actions
            .iter()
            .any(|a| !matches!(a, TurnAction::Command { .. }))
        {
            // The CLI audit knows what a command did; the argv only guesses. Drop the
            // stream's command actions that are the same `hgl-ai` operation.
            self.record.actions.retain(
                |a| !matches!(a, TurnAction::Command { argv, .. } if audited(argv, &actions)),
            );
        }
        self.record.actions.append(&mut actions);
        self.record.files_changed = self.captured.files_changed;
        self.record.runbook = self.runbook.clone();
        let now = self.record.ended_at.clone();
        self.record.sanitize(self.task_dir.as_deref(), &now);
        self.record.fit();
    }
}

fn outcome_parts(outcome: &Outcome) -> (&'static str, Option<String>) {
    match outcome {
        Outcome::Clean => ("clean", None),
        Outcome::Quota(e) => ("quota", Some(e.clone())),
        Outcome::Failed(e) => ("failed", Some(format!("{}: {}", e.ending.text(), e.why))),
        Outcome::Stopped => ("stopped", None),
        Outcome::Shutdown => ("shutdown", None),
        Outcome::Blocked(e) => ("blocked", Some(e.clone())),
        Outcome::Busy(e) => ("busy", Some(e.clone())),
        Outcome::PrepFailed(e) => ("prep-failed", Some(e.clone())),
        Outcome::CannotStart(e) => ("cannot-start", Some(e.clone())),
    }
}

/// Whether a streamed command is one the CLI audit already reported: the `hgl-ai` binary
/// followed by the audited subcommand, whatever path and quoting the shell gave it.
fn audited(argv: &str, audit: &[TurnAction]) -> bool {
    let words: Vec<&str> = argv
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
        .collect();
    let is_cli = |i: usize| {
        words
            .get(i)
            .is_some_and(|w| w.rsplit('/').next() == Some("hgl-ai"))
    };
    let cli = |sub: &str, verb: &str| {
        (0..words.len())
            .any(|i| is_cli(i) && words.get(i + 1) == Some(&sub) && words.get(i + 2) == Some(&verb))
    };
    let gh = (0..words.len()).any(|i| is_cli(i) && words.get(i + 1) == Some(&"gh"));
    audit.iter().any(|a| match a {
        TurnAction::Note { .. } => cli("note", "send"),
        TurnAction::Github { .. } => gh,
        TurnAction::Decision { .. } => cli("decision", "add"),
        TurnAction::Status { .. } => cli("status", "post"),
        TurnAction::Command { .. } => false,
    })
}

/// Remove a previous turn's audit file before this one starts; the directory's turn lock
/// is held. The file is the CLI's only channel to the record, so a stale line would
/// otherwise be read as this turn's action.
pub fn reset_audit(dir: &Path) {
    let _ = std::fs::remove_file(dir.join("turn-audit.jsonl"));
    let _ = std::fs::remove_file(dir.join(PENDING_FILE));
}

/// Whether the turn left a build or an owner question that starts another turn
/// (hgl-ai#1864).
pub fn left_pending(dir: &Path) -> bool {
    dir.join(PENDING_FILE).exists()
}

/// Read the CLI actions this turn appended, bounded in bytes, line length and count.
pub fn read_audit(dir: &Path) -> Vec<TurnAction> {
    let Ok(file) = std::fs::File::open(dir.join("turn-audit.jsonl")) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file.take(AUDIT_MAX_BYTES).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut actions = Vec::new();
    for line in text.lines() {
        if line.len() > AUDIT_LINE_MAX {
            continue;
        }
        if let Ok(action) = serde_json::from_str::<TurnAction>(line.trim()) {
            actions.push(action);
        }
        if actions.len() == ACTION_MAX {
            break;
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::turns::sanitize_field;
    use hgl_ai_proto::{Kind, Seat};

    #[test]
    fn audited_commands_are_dropped_and_audit_actions_kept() {
        let note = TurnAction::Note {
            at: "20261202T143205Z".into(),
            note_kind: Kind::Receipt,
            to: Seat::new("architect").unwrap(),
            repo: Some("hgl-ai".into()),
            issue: 728,
            head: None,
        };
        let audit = vec![note.clone()];
        assert!(audited(
            "hgl-ai note send --to architect --kind receipt",
            &audit
        ));
        assert!(!audited("cargo test -p hgl-ai-bridge", &audit));
        assert!(!audited("git commit -m 'note send'", &audit));
    }

    #[test]
    fn the_audit_file_is_bounded_and_parsed() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("turn-audit.jsonl");
        let long = format!(
            "{{\"kind\":\"decision\",\"at\":\"20261202T143205Z\",\"text\":\"{}\"}}",
            "x".repeat(AUDIT_LINE_MAX)
        );
        std::fs::write(
            &path,
            format!(
                "{{\"kind\":\"status\",\"at\":\"20261202T143205Z\"}}\nnot json\n{}\n",
                long
            ),
        )
        .unwrap();
        let actions = read_audit(d.path());
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], TurnAction::Status { .. }));
        assert!(sanitize_field("x", None, 8).len() <= 8);
        reset_audit(d.path());
        assert!(!path.exists());
    }
}
