//! A running turn's soft time limit (hgl-ai#1572, seats.md 5): one `soft-limit` event,
//! published beside the run. It never stops, delays or outlives the run: the hard limit
//! stays with the process cap.

use std::future::Future;
use std::time::Duration;

use hgl_ai_bridge::BusApi;
use hgl_ai_bridge::adapter::capture::LiveProgress;
use hgl_ai_proto::turns::{TurnAction, sanitize_text};
use hgl_ai_proto::{Event, EventNoteRef, EventTask, Kind, Seat, TaskKey, utc_now_stamp};

/// Actions the progress names, the newest of them.
const LAST_ACTIONS: usize = 3;
const ACTION_BYTES: usize = 160;
const SUMMARY_BYTES: usize = 600;
const PROGRESS_BYTES: usize = 2048;
/// The longest one publication waits for the hub's acknowledgement.
const PUBLISH_ATTEMPT: Duration = Duration::from_secs(30);

/// Run `turn` to its end. Once it has run for `after`, publish `event()` beside it, and
/// again `retry` after an attempt that fails or is not acknowledged within
/// [`PUBLISH_ATTEMPT`], until the hub confirms it. A turn that ends first drops all of
/// that, an unconfirmed publication too.
pub(crate) async fn beside<B: BusApi, T>(
    turn: impl Future<Output = T>,
    bus: &B,
    after: Option<Duration>,
    retry: Duration,
    event: impl FnOnce() -> Event,
) -> T {
    let publish = async {
        let Some(after) = after else { return };
        tokio::time::sleep(after).await;
        let event = event();
        loop {
            let why = match tokio::time::timeout(PUBLISH_ATTEMPT, bus.publish_event(&event)).await {
                Ok(Ok(())) => break,
                Ok(Err(e)) => e.to_string(),
                Err(_) => format!("no acknowledgement in {PUBLISH_ATTEMPT:?}"),
            };
            tracing::warn!(seat = %event.by, event = %event.id, "publishing the soft-limit event: {why}");
            tokio::time::sleep(retry).await;
        }
    };
    tokio::pin!(turn, publish);
    let mut publishing = true;
    loop {
        tokio::select! {
            // A finished turn wins over a limit it reached in the same poll.
            biased;
            out = &mut turn => return out,
            () = &mut publish, if publishing => publishing = false,
        }
    }
}

/// The event of the turn `turn_id`: the seat, the task, the note that started it and the
/// progress so far.
pub(crate) fn event(
    seat: &Seat,
    turn_id: &str,
    task: Option<&TaskKey>,
    note: Option<&(u64, Kind, Seat)>,
    progress: String,
) -> Event {
    let mut event = Event::for_soft_limit(turn_id, utc_now_stamp(), seat.to_string());
    event.repo = task.map(|task| task.repo.clone());
    event.task = task.map(|task| EventTask {
        repo: task.repo.clone(),
        issue: task.issue,
    });
    event.note = note.map(|(seq, kind, from)| EventNoteRef {
        seq: *seq,
        kind: *kind,
        from: from.clone(),
    });
    event.progress = Some(progress);
    event
}

/// What the role knows of a running turn: the limits, the tree's branch, the latest
/// actions (the runtime stream of a captured seat and the CLI audit) and the runtime's
/// summary. Redacted and bounded like every event text.
pub(crate) fn progress(
    soft: Duration,
    hard: Duration,
    file: Option<&hgl_ai_tree::TaskFile>,
    live: &LiveProgress,
    audit: &[TurnAction],
    task_dir: Option<&str>,
) -> String {
    let mut parts = vec![format!(
        "still running past the soft time limit {soft:?}; hard limit {hard:?}"
    )];
    if let Some(file) = file {
        parts.push(crate::turn::tree_progress(file));
    }
    let mut actions: Vec<&TurnAction> = live.latest.iter().chain(audit).collect();
    actions.sort_by(|a, b| a.at().cmp(b.at()));
    if !actions.is_empty() {
        let last: Vec<String> = actions[actions.len().saturating_sub(LAST_ACTIONS)..]
            .iter()
            .map(|a| sanitize_text(&describe(a), task_dir, ACTION_BYTES))
            .collect();
        parts.push(format!(
            "{} actions, latest: {}",
            live.commands.saturating_add(audit.len() as u64),
            last.join(" | ")
        ));
    }
    if let Some(summary) = live.summary.as_deref()
        && !summary.trim().is_empty()
    {
        parts.push(format!(
            "summary: {}",
            sanitize_text(summary.trim(), task_dir, SUMMARY_BYTES)
        ));
    }
    sanitize_text(&parts.join("; "), task_dir, PROGRESS_BYTES)
}

fn describe(action: &TurnAction) -> String {
    match action {
        TurnAction::Command { argv, .. } => format!("ran {argv}"),
        TurnAction::Note { note_kind, to, .. } => format!("sent {note_kind} to {to}"),
        TurnAction::Github {
            op, repo, issue, ..
        } => format!("{op} {}#{issue}", repo.as_deref().unwrap_or("")),
        TurnAction::Decision { .. } => "recorded a decision".into(),
        TurnAction::Status { .. } => "posted a status report".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeBus;
    use tokio::time::{Instant, sleep};

    const SOFT: Duration = Duration::from_secs(90 * 60);
    const HARD: Duration = Duration::from_secs(2 * 3600);
    const RETRY: Duration = Duration::from_secs(15);
    const MARGIN: Duration = Duration::from_secs(1);

    fn sample() -> Event {
        let seat = Seat::new("w1").unwrap();
        event(&seat, "turn-1", None, None, "progress".into())
    }

    /// A turn of `length`, watched by the soft limit.
    async fn turn(bus: &FakeBus, soft: Option<Duration>, length: Duration) -> Duration {
        let start = Instant::now();
        beside(sleep(length), bus, soft, RETRY, sample).await;
        start.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn one_event_when_the_threshold_is_crossed_and_the_turn_goes_on() {
        let bus = FakeBus::default();
        let seen = async {
            sleep(SOFT - MARGIN).await;
            let before = bus.events_published().len();
            sleep(MARGIN * 2).await;
            (before, bus.events_published().len())
        };
        let (ran, seen) = tokio::join!(turn(&bus, Some(SOFT), HARD), seen);
        assert_eq!(seen, (0, 1));
        assert_eq!(ran, HARD, "the event does not end the turn");
        assert_eq!(bus.events_published().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn no_event_after_an_early_finish_or_without_a_soft_limit() {
        let bus = FakeBus::default();
        for (soft, length) in [
            (Some(SOFT), SOFT - MARGIN),
            (Some(SOFT), SOFT),
            (None, HARD),
        ] {
            assert_eq!(turn(&bus, soft, length).await, length);
        }
        sleep(HARD).await;
        assert!(bus.events_published().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_publication_is_repeated_as_the_same_event() {
        let bus = FakeBus::default();
        bus.fail_event_publishes(2);
        turn(&bus, Some(SOFT), HARD).await;
        assert_eq!(bus.events_published().len(), 1);
        let lost = FakeBus::default();
        lost.lose_event_publish_replies(1);
        turn(&lost, Some(SOFT), HARD).await;
        assert_eq!(lost.events_published().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_publication_never_answered_is_repeated_while_the_turn_runs() {
        let bus = FakeBus::default();
        bus.hang_event_publishes(1);
        let seen = async {
            sleep(SOFT + PUBLISH_ATTEMPT + RETRY - MARGIN).await;
            let before = bus.events_published().len();
            sleep(MARGIN * 2).await;
            (before, bus.events_published())
        };
        let (ran, (before, after)) = tokio::join!(turn(&bus, Some(SOFT), HARD), seen);
        assert_eq!((before, after.len()), (0, 1));
        assert_eq!(after[0].id, sample().id);
        assert_eq!(ran, HARD);
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_or_unavailable_hub_does_not_hold_the_turn() {
        let down = FakeBus::default();
        down.fail_event_publishes(usize::MAX);
        assert_eq!(turn(&down, Some(SOFT), HARD).await, HARD);
        let stalled = FakeBus::default();
        stalled.hang_event_publishes(usize::MAX);
        assert_eq!(turn(&stalled, Some(SOFT), HARD).await, HARD);
        assert!(down.events_published().is_empty());
        assert!(stalled.events_published().is_empty());
    }

    #[test]
    fn the_event_is_the_turns_and_valid() {
        let seat = Seat::new("w1").unwrap();
        let task = TaskKey {
            repo: "demo".into(),
            issue: 7,
        };
        let note = (41, Kind::Assign, Seat::new("controller").unwrap());
        let e = event(
            &seat,
            "20261210T120000Z-build.example-w1-7-1",
            Some(&task),
            Some(&note),
            "x".into(),
        );
        e.check().unwrap();
        assert_eq!(e.kind, hgl_ai_proto::EventKind::SoftLimit);
        assert_eq!(e.ending, None);
        assert_eq!(
            e.id,
            event(
                &seat,
                "20261210T120000Z-build.example-w1-7-1",
                None,
                None,
                "y".into()
            )
            .id
        );
        assert_ne!(e.id, sample().id, "another turn, another event");
    }

    #[test]
    fn progress_is_redacted_and_bounded() {
        let secret = format!("ghp_{}", "a".repeat(36));
        let command = |at: &str, argv: String| TurnAction::Command {
            at: at.into(),
            argv,
            exit: None,
        };
        let live = LiveProgress {
            summary: Some("long ".repeat(1000)),
            latest: [
                command("20261210T120000Z", "first".into()),
                command("20261210T120002Z", format!("push {secret} /work/task/src")),
                command("20261210T120003Z", "z".repeat(4000)),
            ]
            .into(),
            commands: 200,
        };
        let audit = [TurnAction::Status {
            at: "20261210T120001Z".into(),
        }];
        let text = progress(SOFT, HARD, None, &live, &audit, Some("/work/task"));
        assert!(text.len() <= PROGRESS_BYTES, "{}", text.len());
        assert!(text.contains("201 actions, latest: posted a status report | ran push"));
        assert!(text.contains("$TASK/src"), "{text}");
        assert!(
            !text.contains(&secret) && !text.contains("ran first"),
            "{text}"
        );
        assert!(text.contains("soft time limit 5400s; hard limit 7200s"));
    }
}
