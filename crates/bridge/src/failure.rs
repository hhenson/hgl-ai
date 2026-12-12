//! The `failed` event of a run (hgl-ai#1023, seats.md 6, roles.md 8): how it ended, the
//! task, the note and the progress so far, with the written rule that retries it when one
//! does. The event names no receiver; the controller reads it in its batch.

use chrono::{DateTime, Utc};
use hgl_ai_config::RetryRule;
use hgl_ai_proto::{EVENT_ID_MAX, Event, EventKind, EventNoteRef, EventRetry, EventTask, Seat};
use serde::{Deserialize, Serialize};

use crate::Bridge;
use crate::bus::BusApi;
use crate::turn::Failure;

/// The `HGL_STATE` prefixes of the controller's exception cursors.
const CURSOR_PREFIX: &str = "failed.seen";
const SOFT_CURSOR_PREFIX: &str = "soft-limit.seen";
/// Failed events one controller batch carries at most. More than this between two
/// controller turns is a hub-sized outage; the prompt stays bounded either way.
pub const CONTROLLER_BATCH_MAX: usize = 100;
/// A new controller seat looks this far back, so it never replays the stream's 14 days.
const BOOTSTRAP: chrono::TimeDelta = chrono::TimeDelta::hours(1);

/// The last failed event a controller's batch carried: its stream sequence and publish
/// time. The next batch reads strictly after both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cursor {
    pub seq: u64,
    pub at: DateTime<Utc>,
}

/// Where the controller's cursor is kept in `HGL_STATE`.
fn event_cursor_key(prefix: &str, seat: &Seat) -> String {
    format!("{prefix}.{seat}")
}

/// The first intake's lower bound, persisted before reading it. Until a clean turn commits
/// the cursor, restarting uses this original bound rather than aging decisions out of a new
/// bootstrap window.
fn bootstrap_key(prefix: &str, seat: &Seat) -> String {
    format!("{prefix}.bootstrap.{seat}")
}

/// The state value that records `seq`/`at` as read.
pub(crate) fn cursor_json(seq: u64, at: DateTime<Utc>) -> String {
    serde_json::to_string(&Cursor { seq, at }).expect("the cursor encodes")
}

impl<B: BusApi> Bridge<B> {
    /// The failed events a controller's turn carries (hgl-ai#1023): the oldest ones after
    /// the cursor its last clean turn left, up to the batch bound. A failed turn leaves
    /// the cursor, so the same events wait for the next batch; the event id lets the
    /// controller skip a duplicate. With no cursor, the oldest of a bounded bootstrap
    /// window is carried; its starting position is persisted before intake so nothing inside
    /// that original window is skipped by a restart.
    pub async fn controller_failed_events(&self, seat: &Seat) -> Vec<(u64, DateTime<Utc>, Event)> {
        self.controller_events(seat, EventKind::Failed, CURSOR_PREFIX)
            .await
    }

    /// Soft-limit warnings enter the same kind of cursor-based exception batch. Their own
    /// cursor and stable event ids make redelivery one logical decision opportunity.
    pub async fn controller_soft_limit_events(
        &self,
        seat: &Seat,
    ) -> Vec<(u64, DateTime<Utc>, Event)> {
        self.controller_events(seat, EventKind::SoftLimit, SOFT_CURSOR_PREFIX)
            .await
    }

    async fn controller_events(
        &self,
        seat: &Seat,
        kind: EventKind,
        prefix: &str,
    ) -> Vec<(u64, DateTime<Utc>, Event)> {
        let key = event_cursor_key(prefix, seat);
        let stored = match self.bus.state_get(&key).await {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(%seat, %kind, "reading the controller's event cursor: {e}; leaving this event kind pending");
                return Vec::new();
            }
        };
        let cursor = match stored.as_deref() {
            Some(value) => match serde_json::from_str::<Cursor>(value) {
                Ok(cursor) => Some(cursor),
                Err(e) => {
                    tracing::warn!(%seat, %kind, "invalid controller event cursor: {e}; leaving this event kind pending");
                    return Vec::new();
                }
            },
            None => None,
        };
        match cursor {
            Some(cursor) => self.events_after(kind, cursor.seq).await,
            None => {
                // The oldest of the window, not the newest: a batch is paged forward by
                // its cursor, so every event in the window is carried exactly once. Preserve
                // its starting position before intake so a crash cannot age an unanswered
                // decision out before the first cursor commit.
                let bootstrap = bootstrap_key(prefix, seat);
                let since = match self.bus.state_get(&bootstrap).await {
                    Ok(Some(value)) => match DateTime::parse_from_rfc3339(&value) {
                        Ok(since) => Some(since.with_timezone(&Utc)),
                        Err(e) => {
                            tracing::warn!(%seat, %kind, "invalid controller bootstrap position: {e}");
                            None
                        }
                    },
                    Ok(None) => {
                        let since = Utc::now() - BOOTSTRAP;
                        let value = since.to_rfc3339();
                        match self.bus.state_put(&bootstrap, &value).await {
                            Ok(()) => Some(since),
                            Err(e) => {
                                tracing::warn!(%seat, %kind, "recording the controller bootstrap position: {e}; no events are taken yet");
                                None
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(%seat, %kind, "reading the controller bootstrap position: {e}; no events are taken yet");
                        None
                    }
                };
                let Some(since) = since else {
                    return Vec::new();
                };
                match self
                    .bus
                    .history_events(&kind.subject(), since, usize::MAX)
                    .await
                {
                    Ok(mut rows) => {
                        rows.truncate(self.opts.controller_failed_max);
                        rows
                    }
                    Err(e) => {
                        tracing::warn!(%seat, %kind, "reading events for the controller: {e}");
                        Vec::new()
                    }
                }
            }
        }
    }

    pub async fn record_failed_cursor(&self, seat: &Seat, seq: u64, at: DateTime<Utc>) {
        self.record_event_cursor(seat, CURSOR_PREFIX, seq, at).await;
    }

    pub async fn record_soft_limit_cursor(&self, seat: &Seat, seq: u64, at: DateTime<Utc>) {
        self.record_event_cursor(seat, SOFT_CURSOR_PREFIX, seq, at)
            .await;
    }

    async fn record_event_cursor(&self, seat: &Seat, prefix: &str, seq: u64, at: DateTime<Utc>) {
        let key = event_cursor_key(prefix, seat);
        let value = cursor_json(seq, at);
        if let Err(e) = self.bus.state_put(&key, &value).await {
            tracing::warn!(%seat, "recording the event cursor: {e}; the events wait for the next batch");
        }
    }

    /// The oldest failed events after `after`, up to the batch bound, read by sequence so
    /// a long absence pages forward instead of dropping the older events. A read error
    /// keeps what was already read; the next batch asks again from the last sequence.
    async fn events_after(&self, kind: EventKind, after: u64) -> Vec<(u64, DateTime<Utc>, Event)> {
        let mut out = Vec::new();
        let mut from = after;
        while out.len() < self.opts.controller_failed_max {
            match self.bus.event_after(&kind.subject(), from).await {
                Ok(Some(row)) => {
                    from = row.0;
                    out.push(row);
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(
                        after = from,
                        "reading failed events for the controller: {e}"
                    );
                    break;
                }
            }
        }
        out
    }
}

/// The prompt section of a controller's failed events, empty when there are none. When
/// the batch is full, it says the rest follow in the next batch.
pub fn batch_lines(events: &[(u64, DateTime<Utc>, Event)], max: usize) -> String {
    use std::fmt::Write as _;
    if events.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\nFailed runs since your last batch. A `controller-ended` outcome is settled: do not \
         assign, move, retry or block its task again. For every other final failure, answer its \
         task: run it again (a new note), move it to another seat, or block it. An event marked \
         `retrying` needs no answer unless it later fails finally; skip an event id you have \
         already answered.\n",
    );
    if events.len() >= max {
        let _ = writeln!(
            s,
            "This batch carries the oldest {max}; more failed events follow in the next batch."
        );
    }
    for (seq, at, event) in events {
        let _ = write!(s, "- `{}` at {}", event.id, at.to_rfc3339());
        let _ = write!(s, ", seat `{}`", event.by);
        if let Some(task) = &event.task {
            let _ = write!(s, ": {}#{}", task.repo, task.issue);
        } else {
            s.push_str(": no task");
        }
        if let Some(note) = &event.note {
            let _ = write!(
                s,
                ", note seq {} ({} from {})",
                note.seq, note.kind, note.from
            );
        }
        if let Some(ending) = &event.ending {
            let _ = write!(s, ": {}", ending_text(ending));
        }
        if let Some(retry) = &event.retry {
            let _ = write!(
                s,
                "; retrying: rule `{}` attempt {}/{} in {}s",
                retry.cause, retry.attempt, retry.count, retry.wait_secs
            );
        } else {
            s.push_str("; final");
        }
        let _ = writeln!(s, "; stream seq {seq}");
        if let Some(progress) = &event.progress {
            let _ = writeln!(
                s,
                "  progress: {}",
                hgl_ai_proto::redact::single_line(progress, 600)
            );
        }
    }
    s
}

/// The prompt section of soft-limit warnings. Every answer names both the exact turn and
/// warning; the worker, not the controller, decides whether its deadline is still valid.
pub fn soft_limit_batch_lines(events: &[(u64, DateTime<Utc>, Event)], max: usize) -> String {
    use std::fmt::Write as _;
    if events.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\nSoft-limit warnings since your last batch. For each warning, record its id and the complete marked answer body as one `hgl-ai decision add` line, then send one authenticated `answer` note to the named seat. Start the body with `soft-limit-answer:` on its own line, then JSON `{\"v\":1,\"turn\":\"TURN\",\"warning\":\"WARNING\",\"decision\":{\"action\":\"go-on\",\"after_secs\":SECONDS},\"reason\":\"REASON\"}` to continue, or replace the decision with `{\"action\":\"end\"}` to end the turn. The turn and warning strings below are the exact values to use. If a warning reappears after an interrupted controller turn, read its recorded decision and send exactly that answer again: a decision record is not proof that the note was sent, and the receiver deduplicates duplicates and stale answers. A go-on extension must be nonzero and its new deadline must be strictly before the original hard deadline; the worker rejects a past, hard-limit, stale or duplicate answer. No answer leaves the original hard limit in force. Send with `hgl-ai note send --to SEAT --kind answer [--repo REPO --issue TASK] --body-file FILE`.\n",
    );
    if events.len() >= max {
        let _ = writeln!(
            s,
            "This batch carries the oldest {max}; more soft-limit warnings follow in the next batch."
        );
    }
    for (seq, at, event) in events {
        let _ = write!(
            s,
            "- `{}` at {}, seat `{}`",
            event.id,
            at.to_rfc3339(),
            event.by
        );
        if let Some(task) = &event.task {
            let _ = write!(s, ": {}#{}", task.repo, task.issue);
        } else {
            s.push_str(": inbox turn");
        }
        if let Some(turn) = &event.turn {
            let _ = write!(s, ", turn `{turn}`");
        } else {
            s.push_str(", legacy warning without a turn id: observe only; do not answer");
        }
        if let Some(note) = &event.note {
            let _ = write!(
                s,
                ", triggering note seq {} ({} from {})",
                note.seq, note.kind, note.from
            );
        }
        let _ = writeln!(s, "; stream seq {seq}");
        if let Some(progress) = &event.progress {
            let _ = writeln!(
                s,
                "  progress: {}",
                hgl_ai_proto::redact::single_line(progress, 600)
            );
        }
    }
    s
}

fn ending_text(ending: &hgl_ai_proto::EventEnding) -> String {
    match ending {
        hgl_ai_proto::EventEnding::Crashed { why: Some(why), .. } => why.clone(),
        hgl_ai_proto::EventEnding::Crashed {
            exit: Some(code), ..
        } => {
            format!("crashed (exit {code})")
        }
        hgl_ai_proto::EventEnding::Crashed { exit: None, .. } => "crashed".into(),
        hgl_ai_proto::EventEnding::Limit { limit } => format!("stopped at the {limit}"),
        hgl_ai_proto::EventEnding::StartFailed { why } => {
            format!("could not start: {why}")
        }
        hgl_ai_proto::EventEnding::ControllerEnded { reason } => {
            format!("controller ended: {reason}")
        }
        hgl_ai_proto::EventEnding::AllowanceSpent => "allowance spent".into(),
    }
}

/// The event a failed run publishes. `retry` is the rule and attempt that schedule one
/// more run; absent for the final failure.
pub(crate) fn failed_event(
    seat: &Seat,
    failure: &Failure,
    note_seq: u64,
    retry: Option<(&RetryRule, u32)>,
) -> Event {
    Event {
        v: hgl_ai_proto::EVENT_VERSION,
        id: match retry {
            Some((_, attempt)) => retry_event_id(seat, note_seq, attempt),
            None => final_event_id(&failure.turn_id, seat, note_seq),
        },
        at: hgl_ai_proto::utc_now_stamp(),
        by: seat.to_string(),
        kind: failure.ending.event().kind(),
        repo: failure.task.as_ref().map(|task| task.repo.clone()),
        commit: None,
        pr: None,
        merge: None,
        forge: None,
        task: failure.task.as_ref().map(|task| EventTask {
            repo: task.repo.clone(),
            issue: task.issue,
        }),
        note: failure.note.as_ref().map(|(seq, kind, from)| EventNoteRef {
            seq: *seq,
            kind: *kind,
            from: from.clone(),
        }),
        turn: None,
        ending: Some(failure.ending.event()),
        progress: Some(failure.progress.clone()),
        retry: retry.map(|(rule, attempt)| EventRetry {
            cause: cause_name(rule.cause).into(),
            attempt,
            count: rule.count,
            wait_secs: rule.wait().as_secs(),
        }),
        tick: None,
        usage: None,
        refusal: None,
    }
}

/// The id of the final failure report of the note at `note_seq`: stable across a rerun or
/// a restart, so a republication after a lost reply is dropped by the hub (r14 P1). The
/// note's stream sequence names one handled note; a restart of the task carries a new
/// note and a new sequence. A turn without a note adds its turn id.
pub(crate) fn final_event_id(turn_id: &str, seat: &Seat, note_seq: u64) -> String {
    let base = if note_seq == 0 {
        format!("{seat}-{turn_id}-failed")
    } else {
        format!("{seat}-{note_seq}-failed")
    };
    bounded_event_id(base)
}

/// The id of a retried attempt's report: the note, the rule application and the attempt.
/// Distinct from the final report's id, and stable for the same attempt.
pub(crate) fn retry_event_id(seat: &Seat, note_seq: u64, attempt: u32) -> String {
    bounded_event_id(format!("{seat}-{note_seq}-failed-r{attempt}"))
}

/// Keep an id inside [`EVENT_ID_MAX`]. Valid seat names bound these ids far below it; a
/// longer turn id still keeps its stamp and its unique tail.
fn bounded_event_id(base: String) -> String {
    if base.len() <= EVENT_ID_MAX {
        return base;
    }
    let keep = EVENT_ID_MAX - 17;
    let tail: String = base
        .chars()
        .rev()
        .take(keep)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let stamp: String = base.chars().take(16).collect();
    format!("{stamp}-{tail}")
}

/// The cause's name as the rule table writes it (`network`, `rate-limit`, `spawn`).
pub(crate) fn cause_name(cause: hgl_ai_config::RetryCause) -> &'static str {
    match cause {
        hgl_ai_config::RetryCause::Network => "network",
        hgl_ai_config::RetryCause::RateLimit => "rate-limit",
        hgl_ai_config::RetryCause::Spawn => "spawn",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_event_ids_are_stable_across_a_rerun_and_retries_are_distinct() {
        let seat = Seat::new("w21").unwrap();
        // The final report of a note has one id whatever turn republishes it: a lost
        // reply or a restart must not create a second report.
        let a = final_event_id("20261206T120000Z-build-1-w21-4242-7", &seat, 41);
        let b = final_event_id("20261206T120100Z-build-1-w21-4242-8", &seat, 41);
        assert_eq!(a, b);
        assert_eq!(a, "w21-41-failed");
        // Attempt reports name their attempt, and differ from the final report.
        let r1 = retry_event_id(&seat, 41, 1);
        let r2 = retry_event_id(&seat, 41, 2);
        assert_ne!(r1, r2);
        assert_ne!(r1, a);
        assert_eq!(r2, "w21-41-failed-r2");
        // A turn without a note keeps the turn id, bounded.
        let long = format!(
            "{}-{}-{}-9",
            "20261206T120000Z",
            "h".repeat(32),
            "s".repeat(32)
        );
        let id = final_event_id(&long, &seat, 0);
        assert!(id.len() <= EVENT_ID_MAX, "{id}");
        assert!(id.starts_with("w21-"));
        assert_eq!(
            cause_name(hgl_ai_config::RetryCause::RateLimit),
            "rate-limit"
        );
    }
}
