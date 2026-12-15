//! A running turn's soft time limit (hgl-ai#1572, hgl-ai#1670, seats.md 5): warnings are
//! published beside the run and authenticated controller answers apply only to that exact
//! turn and warning. The original hard limit stays with the process cap throughout.

use std::future::Future;
use std::time::Duration;

use hgl_ai_bridge::adapter::capture::LiveProgress;
use hgl_ai_bridge::bus::EventBus;
use hgl_ai_bridge::proc::Stop;
use hgl_ai_proto::turns::{TurnAction, sanitize_text};
use hgl_ai_proto::{
    Event, EventNoteRef, EventTask, Kind, Seat, SoftLimitAnswer, SoftLimitDecision, TaskKey,
    utc_now_stamp,
};
use tokio::sync::{mpsc, watch};

/// Actions the progress names, the newest of them.
const LAST_ACTIONS: usize = 3;
const ACTION_BYTES: usize = 160;
const SUMMARY_BYTES: usize = 600;
const PROGRESS_BYTES: usize = 2048;
/// The longest one publication waits for the hub's acknowledgement.
const PUBLISH_ATTEMPT: Duration = Duration::from_secs(30);

/// The live turn's reply input and original hard deadline. The stop sender drives the same
/// TERM/KILL and reap path as the bridge's other stop requests.
pub(crate) struct Control {
    pub turn_id: String,
    pub started: tokio::time::Instant,
    pub hard_at: tokio::time::Instant,
    pub stop: watch::Sender<Stop>,
    pub replies: mpsc::UnboundedReceiver<SoftLimitAnswer>,
}

/// Run `turn` to its end. Each crossed soft deadline publishes `event(sequence, soft)`;
/// failed or unacknowledged attempts retry with the same event after `retry`. A valid go-on
/// answer moves only the next soft deadline. A valid end answer requests normal process
/// cleanup. A turn that finishes first drops every pending publication and keeps its outcome.
pub(crate) async fn beside<B: EventBus, T>(
    turn: impl Future<Output = T>,
    bus: &B,
    after: Option<Duration>,
    retry: Duration,
    mut control: Control,
    mut event: impl FnMut(u64, Duration) -> Event,
) -> T {
    let mut next = after.map(|after| control.started + after);
    let mut soft = after;
    let mut sequence = 0_u64;
    let mut current: Option<Event> = None;
    let mut answered: Option<String> = None;
    let mut publishing: Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>>> = None;
    let mut replies_open = true;
    tokio::pin!(turn);
    loop {
        if publishing.is_none() && next.is_some_and(|at| at <= tokio::time::Instant::now()) {
            next = None;
            sequence += 1;
            let warning = event(sequence, soft.unwrap_or_default());
            answered = None;
            current = Some(warning.clone());
            publishing = Some(Box::pin(async move {
                loop {
                    let why =
                        match tokio::time::timeout(PUBLISH_ATTEMPT, bus.publish_event(&warning))
                            .await
                        {
                            Ok(Ok(())) => break,
                            Ok(Err(e)) => e.to_string(),
                            Err(_) => format!("no acknowledgement in {PUBLISH_ATTEMPT:?}"),
                        };
                    tracing::warn!(seat = %warning.by, event = %warning.id, "publishing the soft-limit event: {why}");
                    tokio::time::sleep(retry).await;
                }
            }));
        }
        tokio::select! {
            // A finished turn wins over a limit or answer it reached in the same poll.
            biased;
            out = &mut turn => return out,
            _ = tokio::time::sleep_until(next.unwrap_or_else(tokio::time::Instant::now)), if next.is_some() => {},
            answer = control.replies.recv(), if replies_open => {
                let Some(answer) = answer else {
                    replies_open = false;
                    continue;
                };
                let Some(warning) = current.as_ref() else { continue };
                let now = tokio::time::Instant::now();
                if now >= control.hard_at || answer.turn != control.turn_id
                    || answer.warning != warning.id
                    || answered.as_deref() == Some(&answer.warning)
                {
                    continue;
                }
                match answer.decision {
                    SoftLimitDecision::GoOn { after_secs } => {
                        let deadline = now.checked_add(Duration::from_secs(after_secs));
                        if deadline.is_some_and(|deadline| deadline > now && deadline < control.hard_at) {
                            soft = Some(Duration::from_secs(after_secs));
                            next = deadline;
                            #[cfg(test)]
                            bus.soft_limit_applied(&answer.warning);
                            answered = Some(answer.warning);
                            // This warning was answered. Do not let an old unconfirmed
                            // publication hold back the next warning's fresh identity.
                            publishing = None;
                        }
                    }
                    SoftLimitDecision::End {} => {
                        answered = Some(answer.warning);
                        next = None;
                        publishing = None;
                        control.stop.send_replace(Stop::SoftLimitEnd(answer.reason));
                        #[cfg(test)]
                        bus.soft_limit_applied(answered.as_deref().unwrap());
                    }
                }
            },
            _ = async {
                match publishing.as_mut() {
                    Some(publishing) => publishing.await,
                    None => std::future::pending().await,
                }
            }, if publishing.is_some() => publishing = None,
        }
    }
}

/// The event of the turn `turn_id`: the seat, the task, the note that started it and the
/// progress so far.
pub(crate) fn event(
    seat: &Seat,
    turn_id: &str,
    warning: u64,
    task: Option<&TaskKey>,
    note: Option<&(u64, Kind, Seat)>,
    progress: String,
) -> Event {
    let mut event =
        Event::for_soft_limit_warning(turn_id, warning, utc_now_stamp(), seat.to_string());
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
    use tokio::time::{Instant, advance};

    const SOFT: Duration = Duration::from_secs(90 * 60);
    const HARD: Duration = Duration::from_secs(2 * 3600);
    const RETRY: Duration = Duration::from_secs(15);
    const MARGIN: Duration = Duration::from_secs(1);

    fn sample() -> Event {
        let seat = Seat::new("w1").unwrap();
        event(&seat, "turn-1", 1, None, None, "progress".into())
    }

    fn control() -> (Control, mpsc::UnboundedSender<SoftLimitAnswer>) {
        let (answers, replies) = mpsc::unbounded_channel();
        let (stop, _) = watch::channel(Stop::None);
        let started = Instant::now();
        (
            Control {
                turn_id: "turn-1".into(),
                started,
                hard_at: started + HARD,
                stop,
                replies,
            },
            answers,
        )
    }

    /// The test owns turn completion independently of the soft-limit timer.
    /// Poll the watcher first at every checkpoint, including the finish tie.
    async fn exercise<T>(
        control: Control,
        bus: &FakeBus,
        soft: Option<Duration>,
        length: Duration,
        scenario: impl Future<Output = T>,
    ) -> T {
        let finish = control.started + length;
        let (done, finished) = tokio::sync::oneshot::channel();
        let run = beside(
            finished,
            bus,
            soft,
            RETRY,
            control,
            |warning, current_soft| {
                event(
                    &Seat::new("w1").unwrap(),
                    "turn-1",
                    warning,
                    None,
                    None,
                    format!("soft {current_soft:?}"),
                )
            },
        );
        tokio::pin!(run);
        let result = tokio::select! {
            biased;
            _ = &mut run => panic!("turn finished before release"),
            result = scenario => result,
        };
        advance(finish - Instant::now()).await;
        done.send(()).unwrap();
        run.await.unwrap();
        result
    }

    async fn turn(bus: &FakeBus, scenario: impl Future<Output = ()>) {
        let (control, _answers) = control();
        exercise(control, bus, Some(SOFT), HARD, scenario).await;
    }

    #[tokio::test(start_paused = true)]
    async fn one_event_when_the_threshold_is_crossed_and_the_turn_goes_on() {
        let bus = FakeBus::default();
        turn(&bus, async {
            advance(SOFT - MARGIN).await;
            assert!(bus.events_published().is_empty());
            advance(MARGIN).await;
            assert_eq!(bus.events_published().len(), 1);
        })
        .await;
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
            let (control, _answers) = control();
            exercise(control, &bus, soft, length, async {}).await;
        }
        advance(HARD).await;
        assert!(bus.events_published().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_publication_is_repeated_as_the_same_event() {
        let bus = FakeBus::default();
        bus.fail_event_publishes(2);
        turn(&bus, async {
            advance(SOFT).await;
            advance(RETRY).await;
            advance(RETRY).await;
        })
        .await;
        assert_eq!(bus.events_published().len(), 1);
        let lost = FakeBus::default();
        lost.lose_event_publish_replies(1);
        turn(&lost, async {
            advance(SOFT).await;
            advance(RETRY).await;
        })
        .await;
        assert_eq!(lost.events_published().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_publication_never_answered_is_repeated_while_the_turn_runs() {
        let bus = FakeBus::default();
        bus.hang_event_publishes(1);
        turn(&bus, async {
            advance(SOFT).await;
            advance(PUBLISH_ATTEMPT).await;
            advance(RETRY - MARGIN).await;
            assert!(bus.events_published().is_empty());
            advance(MARGIN).await;
            let after = bus.events_published();
            assert_eq!(after.len(), 1);
            assert_eq!(after[0].id, sample().id);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_or_unavailable_hub_does_not_hold_the_turn() {
        let down = FakeBus::default();
        down.fail_event_publishes(usize::MAX);
        turn(&down, advance(SOFT)).await;
        let stalled = FakeBus::default();
        stalled.hang_event_publishes(usize::MAX);
        turn(&stalled, advance(SOFT)).await;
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
            1,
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
                1,
                None,
                None,
                "y".into()
            )
            .id
        );
        assert_ne!(e.id, sample().id, "another turn, another event");
    }

    fn answer(turn: &str, warning: &Event, decision: SoftLimitDecision) -> SoftLimitAnswer {
        SoftLimitAnswer {
            v: hgl_ai_proto::SOFT_LIMIT_ANSWER_VERSION,
            turn: turn.into(),
            warning: warning.id.clone(),
            decision,
            reason: "still making progress".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn go_on_moves_only_the_soft_deadline_and_uses_a_fresh_warning() {
        let bus = FakeBus::default();
        let (control, answers) = control();
        let extension = Duration::from_secs(120);
        let actor = async {
            advance(SOFT + MARGIN).await;
            let first = bus.events_published()[0].clone();
            answers
                .send(answer(
                    "another-turn",
                    &first,
                    SoftLimitDecision::GoOn { after_secs: 30 },
                ))
                .unwrap();
            let other_warning =
                Event::for_soft_limit_warning("turn-1", 2, "20261211T000000Z".into(), "w1".into());
            answers
                .send(answer(
                    "turn-1",
                    &other_warning,
                    SoftLimitDecision::GoOn { after_secs: 30 },
                ))
                .unwrap();
            answers
                .send(answer(
                    "turn-1",
                    &first,
                    SoftLimitDecision::GoOn {
                        after_secs: extension.as_secs(),
                    },
                ))
                .unwrap();
            // Delivery retries of the applied answer cannot extend the turn twice.
            answers
                .send(answer(
                    "turn-1",
                    &first,
                    SoftLimitDecision::GoOn { after_secs: 30 },
                ))
                .unwrap();
            tokio::task::yield_now().await;
            advance(extension - MARGIN).await;
            assert_eq!(bus.events_published().len(), 1);
            advance(MARGIN * 2).await;
            let events = bus.events_published();
            assert_eq!(events.len(), 2);
            assert_ne!(events[0].id, events[1].id);
            assert_eq!(events[0].turn, Some("turn-1".into()));
            assert!(events[1].progress.as_deref().unwrap().contains("120s"));
            // The older warning is stale once its replacement exists.
            answers
                .send(answer("turn-1", &first, SoftLimitDecision::End {}))
                .unwrap();
        };
        exercise(control, &bus, Some(SOFT), HARD, actor).await;
        assert_eq!(bus.events_published().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_go_on_deadline_equal_to_the_hard_limit_leaves_the_warning_open() {
        rejected_then_renewed(Duration::ZERO).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_go_on_deadline_beyond_the_hard_limit_leaves_the_warning_open() {
        rejected_then_renewed(MARGIN).await;
    }

    async fn rejected_then_renewed(overrun: Duration) {
        let received_at = SOFT + MARGIN;
        let bus = FakeBus::default();
        let (control, answers) = control();
        let hard_at = control.hard_at;
        let actor = async {
            advance(received_at).await;
            let candidate = HARD - received_at + overrun;
            assert_eq!(Instant::now() + candidate, hard_at + overrun);
            let warning = bus.events_published()[0].clone();
            for interval in [candidate, RETRY] {
                answers
                    .send(answer(
                        "turn-1",
                        &warning,
                        SoftLimitDecision::GoOn {
                            after_secs: interval.as_secs(),
                        },
                    ))
                    .unwrap();
            }
            tokio::task::yield_now().await;
            advance(RETRY - MARGIN).await;
            assert_eq!(bus.events_published().len(), 1);
            advance(MARGIN * 2).await;
            let warnings = bus.events_published();
            assert_eq!(
                warnings.len(),
                2,
                "the short answer was accepted: {overrun:?}"
            );
            assert_ne!(warning.id, warnings[1].id);
            assert_eq!(warnings[1].progress.as_deref(), Some("soft 15s"));
        };
        exercise(control, &bus, Some(SOFT), HARD, actor).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_at_the_hard_deadline_cannot_stop_the_turn() {
        let bus = FakeBus::default();
        let (control, answers) = control();
        let stop = control.stop.subscribe();
        let actor = async {
            advance(SOFT).await;
            advance(HARD - SOFT).await;
            answers
                .send(answer(
                    "turn-1",
                    &bus.events_published()[0],
                    SoftLimitDecision::End {},
                ))
                .unwrap();
        };
        // The cap has reached its limit but its waiter has yet to return.
        exercise(control, &bus, Some(SOFT), HARD + RETRY, actor).await;
        assert_eq!(*stop.borrow(), Stop::None);
    }

    #[tokio::test(start_paused = true)]
    async fn end_requests_normal_stop_with_the_recorded_reason() {
        let bus = FakeBus::default();
        let (control, answers) = control();
        let mut stopped = control.stop.subscribe();
        let running = async {
            stopped
                .wait_for(|stop| matches!(stop, Stop::SoftLimitEnd(_)))
                .await
                .unwrap();
            match stopped.borrow().clone() {
                Stop::SoftLimitEnd(reason) => reason,
                _ => unreachable!(),
            }
        };
        let actor = async {
            advance(SOFT + MARGIN).await;
            let warning = bus.events_published()[0].clone();
            let mut ending = answer("turn-1", &warning, SoftLimitDecision::End {});
            ending.reason = "no longer useful".into();
            answers.send(ending.clone()).unwrap();
            answers.send(ending).unwrap();
        };
        let run = beside(running, &bus, Some(SOFT), RETRY, control, |_, _| sample());
        let (reason, ()) = tokio::join!(biased; run, actor);
        assert_eq!(reason, "no longer useful");
        assert_eq!(bus.events_published().len(), 1);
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
