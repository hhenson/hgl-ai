//! hgl-ai#1572 over the bridge's own delivery and turn path.

use super::*;

const SOFT: Duration = Duration::from_secs(60);

/// A harness whose soft limit comes from the configuration, as a service's does. The hard
/// limit is the cap's own clock, so it is set out of reach of these cases.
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
    let body = serde_json::to_string(&hgl_ai_proto::SoftLimitAnswer {
        v: hgl_ai_proto::SOFT_LIMIT_ANSWER_VERSION,
        turn: turn.into(),
        warning: warning.id.clone(),
        decision,
        reason: "controller test decision".into(),
    })
    .unwrap();
    let mut note = Note::new(seat(from), seat(&warning.by), Kind::Answer, body);
    if let Some(task) = &warning.task {
        note.repo = Some(task.repo.clone());
        note.issue = task.issue;
    }
    note
}

fn hold_script(h: &H) {
    h.script(
        "codex",
        &format!(
            ": > '{started}'\nwhile [ ! -f '{release}' ]; do sleep 0.05; done\ncat '{ok}'",
            started = h.calls.join("started").display(),
            release = h.calls.join("release").display(),
            ok = fixture("codex-ok.jsonl"),
        ),
    );
}

async fn first_warning(h: &H, issue: u64) -> (u64, hgl_ai_proto::Event) {
    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            issue,
            &format!("[claude] Assign: demo#{issue} Soft limit"),
        ),
    );
    let started = h.calls.join("started");
    let advanced = paused_until("the turn running", || started.exists()).await;
    settle(SOFT - advanced + Duration::from_secs(1)).await;
    (a, soft_events(h)[0].clone())
}

#[tokio::test(start_paused = true)]
async fn a_turn_past_its_soft_limit_publishes_once_and_runs_on() {
    let mut h = soft_harness();
    h.cfg.turns.seats = vec![seat("w1")];
    let release = h.calls.join("release");
    h.script(
        "codex",
        &format!(
            "echo '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\",\"command\":\"cargo test -p demo\",\"exit_code\":0}}}}'\n\
             : > '{started}'\n\
             while [ ! -f '{release}' ]; do sleep 0.05; done\n\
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
    let started = h.calls.join("started");
    let advanced = paused_until("the turn running", || started.exists()).await;
    // The turn started at most `advanced` ago.
    settle(SOFT - advanced).await;
    assert!(soft_events(&h).is_empty(), "nothing before the threshold");
    settle(advanced + Duration::from_secs(1)).await;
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

    settle(SOFT).await;
    assert!(h.bus.events(a).is_empty(), "the turn still runs");
    assert_eq!(soft_events(&h).len(), 1);
    std::fs::write(&release, "").unwrap();
    paused_until("the assign settled", || h.bus.events(a) == [Ev::Ack]).await;
    assert!(h.bus.failed_events().is_empty(), "a clean end");
    assert_eq!(h.calls("codex").len(), 1);
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn go_on_applies_to_the_live_turn_and_rejects_foreign_stale_and_duplicate_answers() {
    let mut h = soft_harness();
    h.cfg.turns.seats = vec![seat("w1")];
    hold_script(&h);
    let (tx, j) = h.start(&["w1"]);
    let (a, first) = first_warning(&h, 10).await;
    let mut delivered = Vec::new();
    for (from, turn) in [
        ("r1", first.turn.as_deref().unwrap()),
        ("claude", "other-turn"),
    ] {
        delivered.push(h.bus.push(
            "w1",
            answer(&first, from, turn, hgl_ai_proto::SoftLimitDecision::End),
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
            hgl_ai_proto::SoftLimitDecision::End,
        ),
    ));
    let go_on = answer(
        &first,
        "claude",
        first.turn.as_deref().unwrap(),
        hgl_ai_proto::SoftLimitDecision::GoOn { after_secs: 120 },
    );
    delivered.push(h.bus.push("w1", go_on.clone()));
    delivered.push(h.bus.push("w1", go_on));
    paused_until("all first-warning answers acknowledged", || {
        delivered.iter().all(|seq| h.bus.events(*seq) == [Ev::Ack])
    })
    .await;
    assert!(h.bus.events(a).is_empty(), "the same process continues");
    assert_eq!(h.calls("codex").len(), 1);
    settle(Duration::from_secs(119)).await;
    assert_eq!(soft_events(&h).len(), 1, "nothing before the new deadline");
    settle(Duration::from_secs(2)).await;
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
            hgl_ai_proto::SoftLimitDecision::End,
        ),
    );
    paused_until("the stale answer acknowledged", || {
        h.bus.events(stale) == [Ev::Ack]
    })
    .await;
    assert!(h.bus.events(a).is_empty());
    std::fs::write(h.calls.join("release"), "").unwrap();
    paused_until("the assign settled", || h.bus.events(a) == [Ev::Ack]).await;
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
            hgl_ai_proto::SoftLimitDecision::End,
        ),
    );
    paused_until("the late answer acknowledged", || {
        h.bus.events(late) == [Ev::Ack]
    })
    .await;
    settle(SOFT).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(h.bus.failed_events().is_empty());
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn end_stops_the_live_turn_once_with_controller_ended_and_no_retry() {
    let h = soft_harness();
    hold_script(&h);
    let (tx, j) = h.start(&["w1"]);
    let (a, warning) = first_warning(&h, 11).await;
    let answer_seq = h.bus.push(
        "w1",
        answer(
            &warning,
            "claude",
            warning.turn.as_deref().unwrap(),
            hgl_ai_proto::SoftLimitDecision::End,
        ),
    );
    paused_until("the controller-ended turn settled", || {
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
    settle(SOFT * 2).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert_eq!(h.bus.failed_events().len(), 1);
    stop_paused(tx, j).await;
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
            hgl_ai_proto::SoftLimitDecision::End,
        ),
    );
    paused_until("the legacy answer acknowledged", || {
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
    paused_until("the invalid answer acknowledged without work", || {
        h.bus.events(invalid) == [Ev::Ack]
    })
    .await;
    settle(SOFT).await;
    assert!(h.calls("codex").is_empty());
    assert!(soft_events(&h).is_empty());
    assert!(h.bus.failed_events().is_empty());
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_finishes_early_publishes_no_soft_limit() {
    let h = soft_harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 6, "[claude] Assign: demo#6 Six"),
    );
    paused_until("the assign settled", || h.bus.events(a) == [Ev::Ack]).await;
    settle(SOFT + Duration::from_secs(1)).await;
    assert!(soft_events(&h).is_empty());
    stop_paused(tx, j).await;
}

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
    paused_until("the first controller batch settled", || {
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
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    assert!(h.bus.state("soft-limit.seen.claude").is_some());

    let q2 = h.bus.push(
        "claude",
        note(Kind::Question, "claude", 6, "[claude] Question: next"),
    );
    paused_until("the second controller batch settled", || {
        h.bus.events(q2) == [Ev::Ack]
    })
    .await;
    assert!(!h.calls("codex")[1].stdin.contains(&warning.id));
    stop_paused(tx, j).await;
}

/// The real cap clock: after the soft event, and with nobody answering it, the hard limit
/// stops the run with R2's outcome.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hard_limit_still_stops_a_turn_after_its_soft_event() {
    let mut h = harness();
    h.opts.turn_soft_timeout = Some(Duration::from_secs(1));
    h.opts.turn_timeout = Duration::from_secs(4);
    h.script("codex", "exec sleep 60");
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 7, "[claude] Assign: demo#7 Seven"),
    );
    eventually("the time-limit event and the settled note", || {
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
