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
