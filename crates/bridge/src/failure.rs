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

/// The `HGL_STATE` prefix of the controller's cursor over failed events.
const CURSOR_PREFIX: &str = "failed.seen";
/// Failed events one controller batch carries at most. More than this between two
/// controller turns is a hub-sized outage; the prompt stays bounded either way.
pub(crate) const CONTROLLER_BATCH_MAX: usize = 100;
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
pub(crate) fn cursor_key(seat: &Seat) -> String {
    format!("{CURSOR_PREFIX}.{seat}")
}

/// The cursor to read from: the stored one, or a bounded bootstrap window.
pub(crate) fn cursor_start(stored: Option<&str>, now: DateTime<Utc>) -> (u64, DateTime<Utc>) {
    stored
        .and_then(|v| serde_json::from_str::<Cursor>(v).ok())
        .map_or((0, now - BOOTSTRAP), |c| (c.seq, c.at))
}

/// The state value that records `seq`/`at` as read.
pub(crate) fn cursor_json(seq: u64, at: DateTime<Utc>) -> String {
    serde_json::to_string(&Cursor { seq, at }).expect("the cursor encodes")
}

impl<B: BusApi> Bridge<B> {
    /// The failed events a controller's turn carries (hgl-ai#1023): those published after
    /// the cursor its last clean turn left. A failed turn leaves the cursor, so the same
    /// events wait for the next batch; the event id lets the controller skip a duplicate.
    pub(super) async fn controller_failed_events(
        &self,
        seat: &Seat,
    ) -> Vec<(u64, DateTime<Utc>, Event)> {
        let key = cursor_key(seat);
        let stored = match self.bus.state_get(&key).await {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(%seat, "reading the controller's failed-event cursor: {e}; replaying the bootstrap window");
                None
            }
        };
        let (after, since) = cursor_start(stored.as_deref(), Utc::now());
        match self
            .bus
            .history_events(&EventKind::Failed.subject(), since, CONTROLLER_BATCH_MAX)
            .await
        {
            Ok(rows) => rows
                .into_iter()
                .filter(|(seq, _, _)| *seq > after)
                .collect(),
            Err(e) => {
                tracing::warn!(%seat, "reading failed events for the controller: {e}");
                Vec::new()
            }
        }
    }
}

/// The prompt section of a controller's failed events, empty when there are none.
pub(crate) fn batch_lines(events: &[(u64, DateTime<Utc>, Event)]) -> String {
    use std::fmt::Write as _;
    if events.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\nFailed runs since your last batch. Answer each task: run it again (a new note), \
         move it to another seat, or block it. An event marked `retrying` needs no answer \
         unless it later fails finally; skip an event id you have already answered.\n",
    );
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

fn ending_text(ending: &hgl_ai_proto::EventEnding) -> String {
    match ending {
        hgl_ai_proto::EventEnding::Crashed { exit: Some(code) } => {
            format!("crashed (exit {code})")
        }
        hgl_ai_proto::EventEnding::Crashed { exit: None } => "crashed".into(),
        hgl_ai_proto::EventEnding::Limit { limit } => format!("stopped at the {limit}"),
        hgl_ai_proto::EventEnding::StartFailed { why } => {
            format!("could not start: {why}")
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
        id: event_id(&failure.turn_id, seat, note_seq),
        at: hgl_ai_proto::utc_now_stamp(),
        by: seat.to_string(),
        kind: failure.ending.event().kind(),
        repo: failure.task.as_ref().map(|task| task.repo.clone()),
        commit: None,
        task: failure.task.as_ref().map(|task| EventTask {
            repo: task.repo.clone(),
            issue: task.issue,
        }),
        note: failure.note.as_ref().map(|(seq, kind, from)| EventNoteRef {
            seq: *seq,
            kind: *kind,
            from: from.clone(),
        }),
        ending: Some(failure.ending.event()),
        progress: Some(failure.progress.clone()),
        retry: retry.map(|(rule, attempt)| EventRetry {
            cause: cause_name(rule.cause).into(),
            attempt,
            count: rule.count,
            wait_secs: rule.wait().as_secs(),
        }),
    }
}

/// A stable event id for the run: the turn's own id and the note it handled. The turn id
/// names one turn across a retried publish; a later attempt is a new turn and a new id.
/// The id stays inside [`EVENT_ID_MAX`] for any valid host and seat name.
pub(crate) fn event_id(turn_id: &str, seat: &Seat, note_seq: u64) -> String {
    let base = if turn_id.is_empty() {
        // A turn task that panicked before it named itself: the seat, the note and now.
        format!(
            "{}-{}-failed-{note_seq}",
            hgl_ai_proto::utc_now_stamp(),
            seat
        )
    } else {
        format!("{turn_id}-failed-{note_seq}")
    };
    if base.len() <= EVENT_ID_MAX {
        return base;
    }
    // Valid host and seat names bound a turn id below the limit; a test or a future
    // caller can still pass a longer one. Keep the stamp and the unique tail.
    let keep = EVENT_ID_MAX - 17;
    let tail = &base[base.len() - keep..];
    format!("{}-{tail}", &base[..16])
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
    fn event_ids_are_bounded_and_distinct_per_turn() {
        let seat = Seat::new("w21").unwrap();
        let a = event_id("20261206T120000Z-build-1-w21-4242-7", &seat, 41);
        assert!(a.len() <= EVENT_ID_MAX);
        assert!(a.ends_with("-failed-41"));
        assert_ne!(
            a,
            event_id("20261206T120000Z-build-1-w21-4242-8", &seat, 41)
        );
        let long = format!(
            "{}-{}-{}-9",
            "20261206T120000Z",
            "h".repeat(32),
            "s".repeat(32)
        );
        let id = event_id(&long, &seat, u64::MAX);
        assert!(id.len() <= EVENT_ID_MAX, "{id}");
        assert!(id.starts_with("20261206T120000Z-"));
        assert_eq!(
            cause_name(hgl_ai_config::RetryCause::RateLimit),
            "rate-limit"
        );
    }
}
