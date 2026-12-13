//! hgl-ai#1572 over the bridge's own delivery and turn path.

use super::*;

#[cfg(feature = "integration-tests")]
mod native;

const SOFT: Duration = Duration::from_secs(60);

/// A harness whose soft limit comes from the configuration, as a service's does. The hard
/// limit is the cap's own clock, so it is set out of reach of these cases.
#[cfg(feature = "integration-tests")]
fn soft_harness() -> H {
    let mut h = harness();
    h.cfg.limits.turn_soft_timeout = Some("60s".into());
    h.cfg.validate().unwrap();
    h.opts.turn_soft_timeout = Options::from_config(&h.cfg).turn_soft_timeout;
    h.opts.turn_timeout = Duration::from_secs(7200);
    h
}

fn soft_events(h: &H) -> Vec<hgl_ai_proto::Event> {
    h.bus
        .events_published()
        .into_iter()
        .filter(|e| e.kind == hgl_ai_proto::EventKind::SoftLimit)
        .collect()
}

fn answer(
    warning: &hgl_ai_proto::Event,
    from: &str,
    turn: &str,
    decision: hgl_ai_proto::SoftLimitDecision,
) -> Note {
    let body = format!(
        "{}\n{}",
        hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER,
        serde_json::to_string(&hgl_ai_proto::SoftLimitAnswer {
            v: hgl_ai_proto::SOFT_LIMIT_ANSWER_VERSION,
            turn: turn.into(),
            warning: warning.id.clone(),
            decision,
            reason: "controller test decision".into(),
        })
        .unwrap()
    );
    let mut note = Note::new(seat(from), seat(&warning.by), Kind::Answer, body);
    if let Some(task) = &warning.task {
        note.repo = Some(task.repo.clone());
        note.issue = task.issue;
    }
    note
}

#[cfg(feature = "integration-tests")]
fn hold_script(h: &H) -> hgl_ai_test_hub::signal::Gate {
    h.script(
        "codex",
        &format!(
            "echo ready > '{started}'\nread -r token < '{release}'\ncat '{ok}'",
            started = h.calls.join("started").display(),
            release = h.calls.join("release").display(),
            ok = fixture("codex-ok.jsonl"),
        ),
    );
    hgl_ai_test_hub::signal::Gate::new(&h.calls.join("release"))
}

#[cfg(feature = "integration-tests")]
async fn first_warning(h: &H, issue: u64) -> (u64, hgl_ai_proto::Event) {
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("started"));
    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            issue,
            &format!("[claude] Assign: demo#{issue} Soft limit"),
        ),
    );
    assert_eq!(started.next().await, "ready");
    tokio::time::advance(SOFT).await;
    h.bus
        .until("the first soft-limit warning", || {
            !soft_events(h).is_empty()
        })
        .await;
    let events = soft_events(h);
    assert_eq!(events.len(), 1, "{events:?}");
    (a, events[0].clone())
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn a_turn_past_its_soft_limit_publishes_once_and_runs_on() {
    let mut h = soft_harness();
    h.cfg.turns.seats = vec![seat("w1")];
    let release = h.calls.join("release");
    let gate = hgl_ai_test_hub::signal::Gate::new(&release);
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("started"));
    h.script(
        "codex",
        &format!(
            "echo '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\",\"command\":\"cargo test -p demo\",\"exit_code\":0}}}}'\n\
             echo ready > '{started}'\n\
             read -r token < '{release}'\n\
             cat '{ok}'",
            started = h.calls.join("started").display(),
            release = release.display(),
            ok = fixture("codex-ok.jsonl"),
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 5, "[claude] Assign: demo#5 Five"),
    );
    assert_eq!(started.next().await, "ready");
    h.opts.captured_command.notified().await;
    assert!(soft_events(&h).is_empty(), "nothing before the threshold");
    tokio::time::advance(SOFT).await;
    h.bus
        .until("the warning", || !soft_events(&h).is_empty())
        .await;
    let events = soft_events(&h);
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.by, "w1");
    assert_eq!(
        e.task.as_ref().map(|t| (t.repo.as_str(), t.issue)),
        Some(("demo", 5))
    );
    assert_eq!(
        e.note.as_ref().map(|n| (n.seq, n.kind, n.from.as_str())),
        Some((a, Kind::Assign, "claude"))
    );
    let progress = e.progress.as_deref().unwrap();
    assert!(
        progress.contains("ran cargo test -p demo") && progress.contains("; branch "),
        "{progress}"
    );

    tokio::time::advance(SOFT).await;
    assert!(h.bus.events(a).is_empty(), "the turn still runs");
    assert_eq!(soft_events(&h).len(), 1);
    gate.release();
    h.bus
        .until("the assign settled", || h.bus.events(a) == [Ev::Ack])
        .await;
    assert!(h.bus.failed_events().is_empty(), "a clean end");
    assert_eq!(h.calls("codex").len(), 1);
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn go_on_applies_to_the_live_turn_and_rejects_foreign_stale_and_duplicate_answers() {
    let mut h = soft_harness();
    h.cfg.turns.seats = vec![seat("w1")];
    let release = hold_script(&h);
    let (tx, j) = h.start(&["w1"]);
    let (a, first) = first_warning(&h, 10).await;
    let mut delivered = Vec::new();
    for (from, turn) in [
        ("r1", first.turn.as_deref().unwrap()),
        ("claude", "other-turn"),
    ] {
        delivered.push(h.bus.push(
            "w1",
            answer(&first, from, turn, hgl_ai_proto::SoftLimitDecision::End {}),
        ));
    }
    let mut wrong_warning = first.clone();
    wrong_warning.id = "soft-limit-not-current".into();
    delivered.push(h.bus.push(
        "w1",
        answer(
            &wrong_warning,
            "claude",
            first.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::End {},
        ),
    ));
    for body in [
        format!("{}\n{{not json", hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER),
        format!(
            "{}\n{{\"v\":1,\"turn\":\"{}\",\"warning\":\"{}\",\"decision\":{{\"action\":\"unknown\"}},\"reason\":\"bad\"}}",
            hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER,
            first.turn.as_deref().unwrap(),
            first.id
        ),
        format!(
            "{}\n{{\"v\":1,\"turn\":\"{}\"}}",
            hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER,
            first.turn.as_deref().unwrap()
        ),
        format!(
            "{}\n{{\"v\":1,\"turn\":\"{}\",\"warning\":\"{}\",\"decision\":{{\"action\":\"end\",\"after_secs\":1}},\"reason\":\"invalid end\"}}",
            hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER,
            first.turn.as_deref().unwrap(),
            first.id
        ),
    ] {
        delivered.push(h.bus.push("w1", note(Kind::Answer, "w1", 10, &body)));
    }
    let go_on = answer(
        &first,
        "claude",
        first.turn.as_deref().unwrap(),
        hgl_ai_proto::SoftLimitDecision::GoOn { after_secs: 120 },
    );
    delivered.push(h.bus.push("w1", go_on.clone()));
    delivered.push(h.bus.push("w1", go_on));
    h.bus
        .until("all first-warning answers acknowledged", || {
            delivered.iter().all(|seq| h.bus.events(*seq) == [Ev::Ack])
        })
        .await;
    h.bus.applied(&first.id).await;
    assert!(h.bus.events(a).is_empty(), "the same process continues");
    assert_eq!(h.calls("codex").len(), 1);
    tokio::time::advance(Duration::from_secs(119)).await;
    assert_eq!(soft_events(&h).len(), 1, "nothing before the new deadline");
    tokio::time::advance(Duration::from_secs(1)).await;
    h.bus
        .until("renewed warning", || soft_events(&h).len() > 1)
        .await;
    let events = soft_events(&h);
    assert_eq!(events.len(), 2, "exactly one renewed warning: {events:?}");
    assert_ne!(events[0].id, events[1].id);
    assert_eq!(events[0].turn, events[1].turn);
    assert!(events[1].progress.as_deref().unwrap().contains("120s"));

    // The first warning is now stale, including when its end answer is delivered again.
    let stale = h.bus.push(
        "w1",
        answer(
            &first,
            "claude",
            first.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::End {},
        ),
    );
    h.bus
        .until("the stale answer acknowledged", || {
            h.bus.events(stale) == [Ev::Ack]
        })
        .await;
    assert!(h.bus.events(a).is_empty());
    release.release();
    h.bus
        .until("the assign settled", || h.bus.events(a) == [Ev::Ack])
        .await;
    assert!(
        h.bus.failed_events().is_empty(),
        "a clean finish keeps its outcome"
    );

    // A late answer is acknowledged as control traffic and starts no replacement turn.
    let late = h.bus.push(
        "w1",
        answer(
            &events[1],
            "claude",
            first.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::End {},
        ),
    );
    h.bus
        .until("the late answer acknowledged", || {
            h.bus.events(late) == [Ev::Ack]
        })
        .await;
    tokio::time::advance(SOFT).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(h.bus.failed_events().is_empty());
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn end_stops_the_live_turn_once_with_controller_ended_and_no_retry() {
    let h = soft_harness();
    let _release = hold_script(&h);
    let (tx, j) = h.start(&["w1"]);
    let (a, warning) = first_warning(&h, 11).await;
    let answer_seq = h.bus.push(
        "w1",
        answer(
            &warning,
            "claude",
            warning.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::End {},
        ),
    );
    h.bus
        .until("the controller-ended turn settled", || {
            h.bus.events(a) == [Ev::Ack]
                && h.bus.events(answer_seq) == [Ev::Ack]
                && h.bus.failed_events().len() == 1
        })
        .await;
    let failed = &h.bus.failed_events()[0];
    assert_eq!(failed.task, warning.task);
    assert_eq!(failed.note, warning.note);
    assert_eq!(
        failed.ending,
        Some(hgl_ai_proto::EventEnding::ControllerEnded {
            reason: "controller test decision".into()
        })
    );
    tokio::time::advance(SOFT * 2).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert_eq!(h.bus.failed_events().len(), 1);
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn controller_ended_failure_is_settled_in_the_next_controller_batch() {
    let mut h = soft_harness();
    let mut controller = h.cfg.seats[1].clone();
    controller.name = seat("claude");
    controller.role = Role::Controller;
    controller.headless = true;
    h.cfg.seats.push(controller);
    h.cfg.validate().unwrap();
    let _release = hold_script(&h);
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let (tx, j) = h.start(&["w1", "claude"]);
    let (a, warning) = first_warning(&h, 12).await;
    let answer_seq = h.bus.push(
        "w1",
        answer(
            &warning,
            "claude",
            warning.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::End {},
        ),
    );
    h.bus
        .until("the worker ended", || {
            h.bus.events(a) == [Ev::Ack]
                && h.bus.events(answer_seq) == [Ev::Ack]
                && h.bus.failed_events().len() == 1
        })
        .await;
    let ended = h.bus.failed_events()[0].clone();
    let q = h.bus.push(
        "claude",
        note(
            Kind::Question,
            "claude",
            6,
            "[claude] Question: settled failures",
        ),
    );
    h.bus
        .until("the settled failure reached the controller", || {
            h.bus.events(q) == [Ev::Ack]
        })
        .await;
    let controller_calls = h.calls("claude");
    let prompt = &controller_calls.last().expect("the controller batch").stdin;
    for part in [
        &ended.id,
        "controller ended: controller test decision",
        "`controller-ended` outcome is settled",
        "do not assign, move, retry or block",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    tokio::time::advance(SOFT).await;
    assert_eq!(
        h.calls("codex")
            .iter()
            .filter(|call| call.env.get("HGL_AI_SEAT").map(String::as_str) == Some("w1"))
            .count(),
        1,
        "the settled failure starts no replacement"
    );
    assert_eq!(h.bus.failed_events().len(), 1);
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn a_decision_recorded_before_a_controller_crash_is_resent_on_replay() {
    let mut h = soft_harness();
    let mut controller = h.cfg.seats[1].clone();
    controller.name = seat("claude");
    controller.role = Role::Controller;
    controller.headless = true;
    h.cfg.seats.push(controller);
    h.cfg.validate().unwrap();
    let _release = hold_script(&h);
    let (worker_tx, worker_j) = h.start(&["w1"]);
    let (a, warning) = first_warning(&h, 13).await;
    let planned = answer(
        &warning,
        "claude",
        warning.turn.as_deref().unwrap(),
        hgl_ai_proto::SoftLimitDecision::End {},
    );
    let planned_path = h.calls.join("planned-answer");
    let recorded_path = h.calls.join("recorded-decision");
    let crashed_path = h.calls.join("controller-crashed");
    let sent_path = h.calls.join("recovered-answer");
    std::fs::write(&planned_path, &planned.body).unwrap();
    // The first controller turn commits its decision, then dies before sending. The replay
    // reads that exact record and sends it; no decision is inferred from a clean-looking log.
    h.script(
        "claude",
        &format!(
            "if [ ! -f '{crashed}' ]; then\n\
             cp '{planned}' '{recorded}'\n\
             : > '{crashed}'\n\
             exit 2\n\
             fi\n\
             cp '{recorded}' '{sent}'\n\
             cat '{ok}'",
            crashed = crashed_path.display(),
            planned = planned_path.display(),
            recorded = recorded_path.display(),
            sent = sent_path.display(),
            ok = fixture("claude-ok.jsonl"),
        ),
    );
    let (controller_tx, controller_j) = h.start(&["claude"]);
    let q1 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: decide"),
    );
    // The live worker holds a blocking task. Complete the outstanding controller
    // pull on the paused clock so its catch-up request can run.
    h.bus
        .until("controller question queued", || h.bus.admitted(q1))
        .await;
    tokio::time::advance(h.opts.fetch_wait).await;
    h.bus
        .until("the decision was recorded before the crash", || {
            recorded_path.exists()
                && crashed_path.exists()
                && h.bus.events(q1) == [Ev::Ack]
                && h.bus.failed_events().len() == 1
        })
        .await;
    assert!(h.bus.state("soft-limit.seen.claude").is_none());
    assert!(
        h.bus.events(a).is_empty(),
        "no answer was sent before the crash"
    );
    stop_after_fetch(controller_tx, controller_j).await;

    // Simulate two hours between the interrupted intake and its restart. Both the original
    // cutoff and warning move into the past together: a fresh one-hour bootstrap would omit
    // the warning, while the persisted starting position still carries it.
    let bootstrap_key = "soft-limit.seen.bootstrap.claude";
    let original = h.bus.state(bootstrap_key).expect("persisted intake cutoff");
    let original = chrono::DateTime::parse_from_rfc3339(&original).unwrap();
    let age = chrono::TimeDelta::hours(-2);
    h.bus.shift_event_time(&warning.id, age);
    let aged_cutoff = (original + age).to_rfc3339();
    h.bus.set_state(bootstrap_key, &aged_cutoff);

    let (controller_tx, controller_j) = h.start(&["claude"]);
    let q2 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: replay"),
    );
    h.bus
        .until("controller question queued", || h.bus.admitted(q2))
        .await;
    tokio::time::advance(h.opts.fetch_wait).await;
    h.bus
        .until("the replay recovered the recorded answer", || {
            sent_path.exists() && h.bus.events(q2) == [Ev::Ack] && h.calls("claude").len() == 2
        })
        .await;
    let replay = &h.calls("claude")[1].stdin;
    assert_eq!(
        h.bus.state(bootstrap_key).as_deref(),
        Some(aged_cutoff.as_str())
    );
    assert!(replay.contains(&warning.id), "{replay}");
    assert!(replay.contains("decision record is not proof"), "{replay}");
    assert!(replay.contains(hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER));

    // Deliver the exact recovered body through the normal authenticated-note path.
    let mut recovered = Note::new(
        seat("claude"),
        seat("w1"),
        Kind::Answer,
        std::fs::read_to_string(sent_path).unwrap(),
    );
    recovered.repo = Some("demo".into());
    recovered.issue = 13;
    let answer_seq = h.bus.push("w1", recovered);
    h.bus
        .until("the recovered end settled the worker", || {
            h.bus.events(a) == [Ev::Ack]
                && h.bus.events(answer_seq) == [Ev::Ack]
                && h.bus.failed_events().iter().any(|event| {
                    event.ending
                        == Some(hgl_ai_proto::EventEnding::ControllerEnded {
                            reason: "controller test decision".into(),
                        })
                })
        })
        .await;
    assert_eq!(h.calls("codex").len(), 1);
    stop_after_fetch(controller_tx, controller_j).await;
    stop_after_fetch(worker_tx, worker_j).await;
}

#[tokio::test(start_paused = true)]
async fn legacy_configuration_consumes_an_answer_without_starting_a_turn() {
    let h = harness();
    let warning = hgl_ai_proto::Event::for_soft_limit(
        "turn-without-a-soft-limit",
        "20261211T000000Z".into(),
        "w1".into(),
    );
    let (tx, j) = h.start(&["w1"]);
    let answer_seq = h.bus.push(
        "w1",
        answer(
            &warning,
            "claude",
            warning.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::End {},
        ),
    );
    h.bus
        .until("the legacy answer acknowledged", || {
            h.bus.events(answer_seq) == [Ev::Ack]
        })
        .await;
    let invalid = h.bus.push(
        "w1",
        answer(
            &warning,
            "claude",
            warning.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::GoOn { after_secs: 0 },
        ),
    );
    h.bus
        .until("the invalid answer acknowledged without work", || {
            h.bus.events(invalid) == [Ev::Ack]
        })
        .await;
    let malformed = h.bus.push(
        "w1",
        note(
            Kind::Answer,
            "w1",
            0,
            &format!("{}\n{{not json", hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER),
        ),
    );
    h.bus
        .until("malformed control is acknowledged without work", || {
            h.bus.events(malformed) == [Ev::Ack]
        })
        .await;
    tokio::time::advance(SOFT).await;
    assert!(h.ready_call_dirs("codex").next().is_none());
    assert!(soft_events(&h).is_empty());
    assert!(h.bus.failed_events().is_empty());
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn a_turn_that_finishes_early_publishes_no_soft_limit() {
    let h = soft_harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 6, "[claude] Assign: demo#6 Six"),
    );
    h.bus
        .until("the assign settled", || h.bus.events(a) == [Ev::Ack])
        .await;
    tokio::time::advance(SOFT + Duration::from_secs(1)).await;
    assert!(soft_events(&h).is_empty());
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn controller_intake_carries_one_answerable_warning_and_advances_its_cursor() {
    let mut h = harness();
    let mut controller = h.cfg.seats[0].clone();
    controller.name = seat("claude");
    controller.role = Role::Controller;
    controller.headless = true;
    h.cfg.seats.push(controller);
    h.cfg.validate().unwrap();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let mut warning = hgl_ai_proto::Event::for_soft_limit(
        "20261211T000000Z-build-1-w1-1-1",
        "20261211T000100Z".into(),
        "w1".into(),
    );
    warning.task = Some(hgl_ai_proto::EventTask {
        repo: "demo".into(),
        issue: 10,
    });
    warning.note = Some(hgl_ai_proto::EventNoteRef {
        seq: 1,
        kind: Kind::Assign,
        from: seat("claude"),
    });
    warning.progress = Some("edited src/lib.rs".into());
    h.bus.push_event(warning.clone());
    let (tx, j) = h.start(&["claude"]);
    let q1 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: exceptions"),
    );
    h.bus
        .until("the first controller batch settled", || {
            h.bus.events(q1) == [Ev::Ack]
        })
        .await;
    let prompt = &h.calls("codex")[0].stdin;
    for part in [
        "Soft-limit warnings since your last batch",
        &warning.id,
        warning.turn.as_deref().unwrap(),
        "demo#10",
        "triggering note seq 1",
        "edited src/lib.rs",
        "\"action\":\"go-on\"",
        "\"action\":\"end\"",
        "hgl-ai decision add",
        hgl_ai_proto::SOFT_LIMIT_ANSWER_MARKER,
        "decision record is not proof",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    assert!(h.bus.state("soft-limit.seen.claude").is_some());

    let q2 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: next"),
    );
    h.bus
        .until("the second controller batch settled", || {
            h.bus.events(q2) == [Ev::Ack]
        })
        .await;
    assert!(!h.calls("codex")[1].stdin.contains(&warning.id));
    stop_after_fetch(tx, j).await;
}

/// The real cap clock: after the soft event, and with nobody answering it, the hard limit
/// stops the run with R2's outcome.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hard_limit_still_stops_a_turn_after_its_soft_event() {
    let mut h = harness();
    h.opts.turn_soft_timeout = Some(Duration::from_secs(1));
    h.opts.turn_timeout = Duration::from_secs(4);
    let path = h.calls.join("hold");
    let _gate = hgl_ai_test_hub::signal::Gate::new(&path);
    h.script("codex", &format!("read -r token < '{}'", path.display()));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 7, "[claude] Assign: demo#7 Seven"),
    );
    h.bus
        .until("the time-limit event and the settled note", || {
            h.bus.failed_events().len() == 1 && h.bus.events(a) == [Ev::Ack]
        })
        .await;
    let soft = soft_events(&h);
    let failed = &h.bus.failed_events()[0];
    assert_eq!(soft.len(), 1);
    assert_eq!(soft[0].note, failed.note);
    assert_eq!(soft[0].task, failed.task);
    assert_eq!(
        failed.ending,
        Some(hgl_ai_proto::EventEnding::Limit {
            limit: hgl_ai_proto::EventLimit::Time
        })
    );
    stop(tx, j).await;
    assert_eq!(h.calls("codex").len(), 1);
}
