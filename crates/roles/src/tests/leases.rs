use super::*;

async fn next_heartbeat(h: &H) {
    let writes = h.bus.host_records().len();
    tokio::time::advance(h.opts.heartbeat_every).await;
    h.bus
        .until("next heartbeat", || h.bus.host_records().len() > writes)
        .await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn a_seat_whose_lease_another_bridge_holds_is_not_served() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.steal_lease("seat.w1", "build-2 pid 9 (bridge)");
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "hello"),
    );
    h.bus
        .until("a heartbeat", || h.bus.last_host().is_some())
        .await;
    next_heartbeat(&h).await;
    assert!(h.bus.events(n).is_empty(), "build-2 holds w1");
    assert!(h.calls("codex").is_empty());
    assert!(h.bus.last_host().unwrap().seats.is_empty());
    assert_eq!(
        h.bus.lease_holder("seat.w1").as_deref(),
        Some("build-2 pid 9 (bridge)")
    );
    // A live process of this host named as holder (pid 1 always exists): not taken over.
    h.bus.steal_lease("seat.w1", "build-1 pid 1 (bridge)");
    next_heartbeat(&h).await;
    assert!(h.bus.events(n).is_empty());
    // The other bridge lets go: this one takes the seat.
    h.bus.drop_lease("seat.w1");
    h.bus.until("served", || h.bus.events(n) == [Ev::Ack]).await;
    let ours = format!("build-1 pid {} (bridge) id ", std::process::id());
    assert!(h.bus.lease_holder("seat.w1").unwrap().starts_with(&ours));
    stop_after_fetch(tx, j).await;
    assert_eq!(h.bus.lease_holder("seat.w1"), None, "released at shutdown");
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn the_lease_of_a_crashed_bridge_of_this_host_is_taken_over() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    // Above the largest Linux pid: no such process.
    h.bus
        .steal_lease("seat.w1", "build-1 pid 999999999 (bridge)");
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "hello"),
    );
    h.bus
        .until("served at once", || h.bus.events(n) == [Ev::Ack])
        .await;
    let ours = h.bus.lease_holder("seat.w1").unwrap();
    assert!(ours.starts_with(&format!("build-1 pid {} (bridge) id ", std::process::id())));
    stop_after_fetch(tx, j).await;

    // Likewise the lease of a `note wait` of this host that is gone.
    h.bus
        .steal_lease("seat.w1", "build-1 pid 999999999 (note wait)");
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "again"),
    );
    h.bus
        .until("served at once", || h.bus.events(n) == [Ev::Ack])
        .await;
    assert_eq!(h.bus.lease_holder("seat.w1"), Some(ours.clone()));
    stop_after_fetch(tx, j).await;

    // A dead holder of another machine that shares the label (another host id): not ours.
    let id = ours.rsplit(' ').next().unwrap();
    let other = format!("build-1 pid 999999999 (bridge) id {}", "f".repeat(id.len()));
    h.bus.steal_lease("seat.w1", &other);
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "third"),
    );
    h.bus
        .until("a heartbeat", || h.bus.last_host().is_some())
        .await;
    next_heartbeat(&h).await;
    assert!(
        h.bus.events(n).is_empty(),
        "not taken from the other machine"
    );
    assert_eq!(h.bus.lease_holder("seat.w1"), Some(other));
    h.bus.drop_lease("seat.w1");
    h.bus
        .until("served once it lets go", || h.bus.events(n) == [Ev::Ack])
        .await;
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn a_lost_seat_lease_stops_the_seat() {
    let h = harness();
    let pid = h.calls.join("pid");
    let started = hgl_ai_test_hub::signal::Signal::new(&pid);
    let _hold = hgl_ai_test_hub::signal::Gate::new(&pid.with_extension("hold"));
    h.script(
        "codex",
        &format!(
            "echo $$ > '{p}'; read -r token < '{p}.hold'",
            p = pid.display()
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 30, "[claude] Assign: demo#30 Thirty"),
    );
    let p: i32 = started.next().await.parse().unwrap();
    tokio::time::advance(h.opts.heartbeat_every).await;
    h.bus
        .until("advertised", || {
            h.bus.last_host().is_some_and(|r| r.seats.len() == 1)
        })
        .await;
    h.bus.steal_lease("seat.w1", "build-2 pid 9 (bridge)");
    tokio::time::advance(h.opts.heartbeat_every).await;
    h.bus
        .until("the turn's note handed back", || {
            h.bus.events(a) == [Ev::Nak(Duration::from_millis(50))]
        })
        .await;
    assert!(!alive(p));
    h.bus
        .until("the controller told", || {
            !h.bus
                .sent_containing("the seat lease seat.w1 is no longer ours")
                .is_empty()
        })
        .await;
    let told = h
        .bus
        .sent_containing("the seat lease seat.w1 is no longer ours");
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].recipient.as_str(), "claude");
    assert!(
        told[0].body.contains("stopped its running turn"),
        "{}",
        told[0].body
    );
    h.bus
        .until("no longer advertised", || {
            h.bus.last_host().is_some_and(|r| r.seats.is_empty())
        })
        .await;
    // The redelivered note waits for the seat's new holder.
    next_heartbeat(&h).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert_eq!(h.bus.events(a), [Ev::Nak(Duration::from_millis(50))]);
    stop_after_fetch(tx, j).await;
    assert_eq!(
        h.bus.lease_holder("seat.w1").as_deref(),
        Some("build-2 pid 9 (bridge)"),
        "the new holder's lease is left alone"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn a_seat_held_elsewhere_is_not_served() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let held = FileLock::try_exclusive(&h.cfg.seat_lock_path(&seat("w1")).unwrap())
        .unwrap()
        .unwrap();
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "hello"),
    );
    h.bus
        .until("a heartbeat", || h.bus.last_host().is_some())
        .await;
    next_heartbeat(&h).await;
    assert!(h.bus.events(n).is_empty());
    assert!(h.calls("codex").is_empty());
    assert!(
        h.bus.last_host().unwrap().seats.is_empty(),
        "an unserved seat is not advertised"
    );
    drop(held);
    h.bus.until("served", || h.bus.events(n) == [Ev::Ack]).await;
    let c = &h.calls("codex")[0];
    assert_eq!(c.cwd, h.work().join("w1/_inbox").display().to_string());
    h.bus
        .until("advertised", || {
            h.bus.last_host().is_some_and(|r| r.seats.len() == 1)
        })
        .await;
    stop_after_fetch(tx, j).await;
}

#[test]
fn controllers_are_not_served_unless_named() {
    let h = harness();
    let mut cfg = h.cfg.clone();
    cfg.seats.push(SeatConfig {
        name: seat("claude"),
        role: Role::Controller,
        binding: Binding {
            profile: None,
            runtime: Runtime::Claude,
            family: None,
            tier: Some(Tier::Frontier),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: None,
        headless: false,
    });
    let trees = Trees::with(
        Layout::new(h.work()).unwrap(),
        "build-1",
        &cfg.github,
        h.git.clone(),
    );
    let deps = Deps {
        closed: Arc::new(|_: &str, _: u64, _: bool| None),
        pr: Arc::new(hgl_ai_tree::stale::Unknown),
        title: h.title.clone(),
        pulls: Arc::new(hgl_ai_tree::stale::Unknown),
        ready: Arc::new(hgl_ai_tree::stale::Unknown),
    };
    let b = Bridge::new(
        cfg,
        h.bus.clone(),
        Service::new(trees, deps),
        h.disk.clone(),
        h.opts.clone(),
    );
    let names = |v: Vec<SeatConfig>| {
        v.into_iter()
            .map(|s| s.name.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(b.select(&[]).unwrap()), ["w1", "r1"]);
    assert_eq!(names(b.select(&[seat("claude")]).unwrap()), ["claude"]);
    assert!(b.select(&[seat("nope")]).is_err());

    // A headless controller is served without being named (OWN-7).
    let mut cfg = h.cfg.clone();
    let mut ctl = b.config().seat("claude").unwrap().clone();
    ctl.headless = true;
    cfg.seats.push(ctl);
    let trees = Trees::with(
        Layout::new(h.work()).unwrap(),
        "build-1",
        &cfg.github,
        h.git.clone(),
    );
    let deps = Deps {
        closed: Arc::new(|_: &str, _: u64, _: bool| None),
        pr: Arc::new(hgl_ai_tree::stale::Unknown),
        title: h.title.clone(),
        pulls: Arc::new(hgl_ai_tree::stale::Unknown),
        ready: Arc::new(hgl_ai_tree::stale::Unknown),
    };
    let b = Bridge::new(
        cfg,
        h.bus.clone(),
        Service::new(trees, deps),
        h.disk.clone(),
        h.opts.clone(),
    );
    assert_eq!(names(b.select(&[]).unwrap()), ["w1", "r1", "claude"]);
}

#[tokio::test(start_paused = true)]
async fn a_seat_another_hosts_bridge_serves_is_not_served() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.put_host(hgl_ai_proto::HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-2".into(),
        seats: vec![hgl_ai_proto::SeatRecord {
            profile: None,
            seat: seat("w1"),
            role: Role::Implementor,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.1-sol".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: false,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    });
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "hello"),
    );
    next_heartbeat(&h).await;
    assert!(h.bus.events(n).is_empty(), "build-2 serves w1");
    assert!(h.ready_call_dirs("codex").next().is_none());
    stop_after_fetch(tx, j).await;
    assert!(
        matches!(h.bus.deleted_hosts().as_slice(), [key] if key.starts_with("bridge.build-1."))
    );
}

/// The bot's P1 (hgl-ai PR 1): the hub stops answering (a partition), so no refresh says
/// the lease is lost while it runs out. The seat stops, its turn and notes with it, once the
/// lease has gone unrefreshed for half the bucket's `max_age`: before it can expire and
/// another host take it. Until the hub answers again the seat cannot be taken again; then
/// the bridge serves it again.
///
/// hgl-ai#41: the bounds are measured from the last refresh the hub confirmed (the fake
/// records it; no refresh succeeds once `refresh_down` returns), not from when the test cut
/// the hub, and the seat's note waits for its notice, which the bridge sends after handing
/// the notes back.
#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn an_unrefreshed_lease_stops_the_seat_before_it_can_expire() {
    let h = harness();
    let max_age = Duration::from_secs(3);
    h.bus.set_lease_max_age(max_age);
    let pid = h.calls.join("pid");
    let started = hgl_ai_test_hub::signal::Signal::new(&pid);
    let _hold = hgl_ai_test_hub::signal::Gate::new(&pid.with_extension("hold"));
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" -eq 1 ]; then echo $$ > '{p}'; read -r token < '{p}.hold'; fi\ncat '{f}'",
            p = pid.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 60, "[claude] Assign: demo#60 Sixty"),
    );
    let agent: i32 = started.next().await.parse().unwrap();
    h.bus.refresh_down(true);
    let confirmed = h
        .bus
        .lease_confirmed_at("seat.w1")
        .expect("the seat lease held");
    // The running process keeps Tokio's blocking pool busy. Drive the
    // refresh explicitly through the first failed confirmation at half-age.
    tokio::time::advance(max_age / 2).await;
    h.bus
        .until("its note handed back", || {
            h.bus.events(a).first() == Some(&Ev::Nak(Duration::from_millis(50)))
        })
        .await;
    assert!(!alive(agent));
    // The bus records when the bridge decided the lease was lost, on the runtime's
    // clock: the decision is measured there, not at the moment the test happens to
    // observe the stopped turn (the child's real death takes wall-clock time).
    let (start, _) = h.bus.lease_stops()[&seat("w1")];
    let start = start.duration_since(confirmed);
    assert!(
        start < max_age,
        "stopped {start:?} after the last refresh, when the lease could have expired"
    );
    assert!(
        start >= max_age / 2,
        "not before the deadline: {start:?} after the last refresh"
    );
    h.bus
        .until("the seat told", || {
            !h.bus.sent_containing("was not refreshed for").is_empty()
        })
        .await;
    // While the hub does not answer the seat cannot be taken again: nothing more runs.
    h.bus
        .until("a take refused", || h.bus.lease_takes_refused() > 0)
        .await;
    assert_eq!(h.calls("codex").len(), 1, "one turn while the hub is down");
    h.bus.refresh_down(false);
    h.bus
        .until("served again, the note run", || {
            h.bus.events(a).last() == Some(&Ev::Ack)
        })
        .await;
    assert_eq!(h.calls("codex").len(), 2);
    assert_eq!(
        h.bus.sent_containing("was not refreshed for").len(),
        1,
        "told once"
    );
    stop_after_fetch(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_hanging_refresh_stops_one_seat_before_its_lease_can_expire() {
    hanging_refreshes_stop_every_seat_before_its_lease_can_expire(1).await;
}

#[tokio::test(start_paused = true)]
async fn hanging_refreshes_stop_three_seats_before_their_leases_can_expire() {
    hanging_refreshes_stop_every_seat_before_its_lease_can_expire(3).await;
}

#[tokio::test(start_paused = true)]
async fn hanging_refreshes_stop_twenty_seats_before_their_leases_can_expire() {
    hanging_refreshes_stop_every_seat_before_its_lease_can_expire(20).await;
}

const AGE: Duration = Duration::from_secs(3);

fn short_leases() -> (H, tokio::sync::mpsc::UnboundedReceiver<ScriptedTurn>) {
    let mut h = harness();
    h.bus.set_lease_max_age(AGE);
    let defaults = Options::from_config(&h.cfg);
    h.opts.heartbeat_every = defaults.heartbeat_every;
    h.opts.in_progress_every = defaults.in_progress_every;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    h.turns = Some(tx);
    (h, rx)
}

fn taskless(h: &H) -> u64 {
    h.bus.push(
        "w1",
        Note::new(seat("claude"), seat("w1"), Kind::Note, "hello"),
    )
}

#[tokio::test(start_paused = true)]
async fn a_stale_host_lookup_cannot_admit_a_displaced_seat() {
    for fail in [false, true] {
        let (h, mut turns) = short_leases();
        let lookup = h.bus.pause_host_lookup(fail);
        let (tx, j) = h.start(&["w1"]);
        lookup.entered().await;
        tokio::time::advance(AGE).await;
        let other = "build-2 pid 9 (bridge)";
        h.bus.steal_lease("seat.w1", other);
        let seq = taskless(&h);
        lookup.resume();
        tokio::select! {
            _ = turns.recv() => panic!("started a turn after takeover"),
            _ = h.bus.until("successor refused our retry", || h.bus.held_takes() > 0) => {}
        }
        stop_after_fetch(tx, j).await;
        assert!(h.bus.host_records().iter().all(|r| r.seats.is_empty()));
        assert!(h.bus.events(seq).is_empty());
        assert_eq!(h.bus.lease_holder("seat.w1").as_deref(), Some(other));
    }
}

async fn assert_worker_renews(h: &H, span: Duration) {
    let first = h.bus.lease_confirmed_at("seat.w1").unwrap();
    h.bus
        .until("worker renewed", || {
            h.bus.lease_confirmed_at("seat.w1").unwrap() >= first + span
        })
        .await;
    let confirmations = h.bus.confirmations("seat.w1");
    for pair in confirmations.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(
            gap < AGE,
            "worker lease expired between confirmations: {gap:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_lifetime_read_defers_service_then_renews_at_bucket_speed() {
    let (h, mut turns) = short_leases();
    h.bus.fail_next_age_read();
    let (tx, j) = h.start(&["w1"]);
    let seq = taskless(&h);
    let (_, finish) = turns.recv().await.unwrap();
    assert_eq!(h.bus.age_reads(), 2);
    assert_worker_renews(&h, AGE / 6).await;
    finish.send(hgl_ai_bridge::turn::Outcome::Clean).unwrap();
    assert_eq!(h.bus.wait_settled(seq).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_known_loss_stops_dispatch_before_a_peers_refresh_completes() {
    let (mut h, mut turns) = short_leases();
    let mut peer = h.cfg.seats[0].clone();
    peer.name = seat("w2");
    h.cfg.seats.push(peer);
    let (tx, j) = h.start(&["w1", "w2"]);
    h.bus
        .until("both served", || {
            h.bus.last_host().is_some_and(|r| r.seats.len() == 2)
        })
        .await;
    let peer = h.bus.pause_refresh("seat.w2");
    h.bus.steal_lease("seat.w1", "build-2 pid 9 (bridge)");
    peer.entered().await;
    let stalled = tokio::time::Instant::now();
    let seq = taskless(&h);
    tokio::select! {
        _ = turns.recv() => panic!("dispatched after LeaseLost"),
        _ = h.bus.until("w1 stopped", || h.bus.lease_stops().contains_key(&seat("w1"))) => {}
    }
    assert!(h.bus.lease_stops()[&seat("w1")].0 < stalled + AGE / 6);
    peer.resume();
    stop_after_fetch(tx, j).await;
    assert!(!h.bus.events(seq).contains(&Ev::Ack));
}

#[tokio::test(start_paused = true)]
async fn a_stopping_turn_fences_another_host_until_exit() {
    use hgl_ai_bridge::{proc::Stop, turn::Outcome};

    let (mut h, mut turns) = short_leases();
    h.opts.heartbeat_every = AGE / 6;
    let (tx_a, a) = h.start(&["w1"]);
    let seq = taskless(&h);
    let (mut job, finish) = turns.recv().await.unwrap();
    let refresh = h.bus.pause_refresh("seat.w1");
    let last = h.bus.lease_confirmed_at("seat.w1").unwrap();
    job.stop.changed().await.unwrap();
    assert_eq!(*job.stop.borrow(), Stop::Graceful(Duration::ZERO));

    // A is still reaping the turn. Publish another heartbeat before B
    // acquires the expired lease and checks the host record.
    next_heartbeat(&h).await;
    let heartbeat = h.bus.last_host().unwrap();
    tokio::time::advance((last + AGE).duration_since(tokio::time::Instant::now())).await;
    h.bus.drop_lease("seat.w1");
    refresh.resume();
    let lookup = h.bus.pause_host_lookup(false);
    let other = h.other_host("build-2");
    let (tx_b, b) = h.start_with(&other, &["w1"]);
    lookup.entered().await;
    assert!(
        h.bus
            .lease_holder("seat.w1")
            .unwrap()
            .starts_with("build-2 ")
    );
    lookup.resume();
    h.bus
        .until("B released the lease or advertised w1", || {
            h.bus.lease_holder("seat.w1").is_none()
                || h.bus
                    .last_host()
                    .is_some_and(|r| r.host == other.host && !r.seats.is_empty())
        })
        .await;
    assert!(
        h.bus.lease_holder("seat.w1").is_none(),
        "B admitted w1 while A was stopping"
    );
    assert!(heartbeat.seats.iter().any(|s| s.seat == seat("w1")));
    assert!(h.bus.events(seq).is_empty());

    // Prevent A from racing B for the next acquisition.
    tx_a.send(RunState::Shutdown).unwrap();
    finish.send(Outcome::Shutdown).unwrap();
    a.await.unwrap().unwrap();
    let (next, finish) = turns.recv().await.unwrap();
    assert_eq!(next.notes[0].0, seq);
    assert!(
        h.bus
            .lease_holder("seat.w1")
            .unwrap()
            .starts_with("build-2 ")
    );
    finish.send(Outcome::Clean).unwrap();
    h.bus
        .until("B acknowledged redelivery", || {
            h.bus.events(seq).contains(&Ev::Ack)
        })
        .await;
    stop_after_fetch(tx_b, b).await;
    assert_eq!(h.bus.events(seq), [Ev::Nak(h.opts.nak_delay), Ev::Ack]);
}

async fn stopped_and_returned(h: &H, seq: u64, (mut job, finish): ScriptedTurn) -> Duration {
    use crate::fake::ShutdownEvent::{Finished, Nak, TurnExited};
    use hgl_ai_bridge::{proc::Stop, turn::Outcome};
    let last = h.bus.lease_confirmed_at("seat.w1").unwrap();
    job.stop.changed().await.unwrap();
    assert_eq!(*job.stop.borrow(), Stop::Graceful(Duration::ZERO));
    assert!(
        h.bus.events(seq).is_empty(),
        "settled before the turn exited"
    );
    assert!(h.bus.shutdown_events(&seat("w1")).is_empty());
    finish.send(Outcome::Shutdown).unwrap();
    h.bus
        .until("lease shutdown finished", || {
            h.bus.lease_stops()[&seat("w1")].1.is_some()
        })
        .await;
    let (stopped, finished) = h.bus.lease_stops()[&seat("w1")];
    assert_eq!(
        h.bus.shutdown_events(&seat("w1")),
        [TurnExited, Nak(seq), Finished]
    );
    assert_eq!(h.bus.events(seq), [Ev::Nak(h.opts.nak_delay)]);
    assert!(
        finished.unwrap().duration_since(last) < AGE,
        "return outlived its lease"
    );
    stopped.duration_since(last)
}

#[tokio::test(start_paused = true)]
async fn stalled_adoption_does_not_block_worker_renewal_or_partition_stop() {
    for partition in [false, true] {
        let (mut h, mut turns) = short_leases();
        let mut controller = h.cfg.seats[0].clone();
        controller.name = seat("claude");
        controller.role = Role::Controller;
        controller.headless = true;
        h.cfg.seats.push(controller);
        h.bus.hold_release_gets();
        let (tx, j) = h.start(&["w1", "claude"]);
        let seq = taskless(&h);
        let running = turns.recv().await.unwrap();
        h.bus
            .until("adoption read", || h.bus.release_gets_held() == 1)
            .await;
        let adoption = h.bus.pause_refresh("seat.claude");
        h.bus.release_release_gets();
        adoption.entered().await;
        if partition {
            h.bus.refresh_down(true);
            h.bus.refresh_hangs(true);
            assert!(stopped_and_returned(&h, seq, running).await >= AGE / 2);
        } else {
            assert_worker_renews(&h, AGE).await;
            assert!(!running.0.stop.has_changed().unwrap());
            running.1.send(hgl_ai_bridge::turn::Outcome::Clean).unwrap();
            assert_eq!(h.bus.wait_settled(seq).await, [Ev::Ack]);
        }
        adoption.resume();
        stop_after_fetch(tx, j).await;
        if partition {
            assert_eq!(h.bus.events(seq), [Ev::Nak(h.opts.nak_delay)]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_progress_flush_cannot_delay_lease_shutdown() {
    for takeover in [true, false] {
        let (h, mut turns) = short_leases();
        let progress = h.bus.pause_progress();
        let (tx, j) = h.start(&["w1"]);
        let seq = taskless(&h);
        let running = turns.recv().await.unwrap();
        progress.entered().await;
        if takeover {
            h.bus.steal_lease("seat.w1", "build-2 pid 9 (bridge)");
            assert!(stopped_and_returned(&h, seq, running).await < AGE / 2);
        } else {
            h.bus.refresh_down(true);
            assert!(stopped_and_returned(&h, seq, running).await >= AGE / 2);
        }
        progress.resume();
        stop_after_fetch(tx, j).await;
        assert_eq!(h.bus.events(seq), [Ev::Nak(h.opts.nak_delay)]);
    }
}
