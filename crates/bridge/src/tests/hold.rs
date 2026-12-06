//! The dispatch hold (hgl-ai#1154): a held seat gets no delivery and starts no turn; its
//! notes wait, unacknowledged and in order, and run once when the hold clears.

use hgl_ai_proto::SeatHeld;
use hgl_ai_proto::dispatch_hold::{Hold, Holds, KEY};

use super::*;

fn holds(host: Option<&str>, seats: &[&str]) -> String {
    let mut hs = Holds::default();
    hs.add(Hold {
        id: 0,
        host: host.map(String::from),
        seats: seats.iter().map(|s| seat(s)).collect(),
        reason: "storage cutover".into(),
        by: "controller".into(),
        at: "20261205T140200Z".into(),
    })
    .unwrap();
    serde_json::to_string(&hs).unwrap()
}

/// What the newest heartbeat says of `name`'s hold.
fn held(h: &H, name: &str) -> Option<SeatHeld> {
    h.bus
        .last_host()?
        .seats
        .into_iter()
        .find(|s| s.seat.as_str() == name)?
        .held
}

fn served(h: &H, name: &str) -> bool {
    h.bus
        .last_host()
        .is_some_and(|r| r.seats.iter().any(|s| s.seat.as_str() == name))
}

fn controller_harness() -> (H, Config) {
    let mut h = harness();
    h.opts.hold_poll = Duration::from_secs(1);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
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
        headless: true,
    });
    cfg.validate().unwrap();
    (h, cfg)
}

/// A held seat runs nothing for its queued notes and acknowledges none; the heartbeat
/// shows the hold and the count. Cleared, each note runs once, in stream order.
#[tokio::test(start_paused = true)]
async fn a_held_seat_keeps_its_notes_until_the_clear() {
    let mut h = harness();
    h.opts.hold_poll = Duration::from_secs(1);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.set_state(KEY, &holds(None, &["w1"]));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 70, "[claude] Assign: demo#70 First"),
    );
    let b = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 71, "[claude] Assign: demo#71 Second"),
    );
    paused_until("the hold advertised with both notes", || {
        held(&h, "w1").is_some_and(|x| x.queued == 2)
    })
    .await;
    let x = held(&h, "w1").unwrap();
    assert_eq!(
        (x.id, x.reason.as_str()),
        (Some(1), "storage cutover"),
        "{x:?}"
    );
    settle(Duration::from_secs(10)).await;
    assert!(h.calls("codex").is_empty(), "no turn while held");
    assert!(h.bus.events(a).is_empty() && h.bus.events(b).is_empty());
    assert!(h.bus.progressed(a), "kept alive while held");
    // A hold of another seat, or of this seat on another host, does not hold it.
    h.bus.set_state(KEY, &holds(Some("build-2"), &["w1"]));
    paused_until("both acked", || {
        h.bus.events(a) == [Ev::Ack] && h.bus.events(b) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 2, "each note runs once");
    assert!(calls[0].stdin.contains("demo#70"), "{}", calls[0].stdin);
    assert!(calls[1].stdin.contains("demo#71"), "{}", calls[1].stdin);
    paused_until("the hold no longer advertised", || {
        served(&h, "w1") && held(&h, "w1").is_none()
    })
    .await;
    stop_paused(tx, j).await;
}

/// A hold of every seat holds a seat; one that cannot be read holds it too.
#[tokio::test(start_paused = true)]
async fn an_unreadable_hold_holds_and_a_fleet_hold_covers_the_seat() {
    let mut h = harness();
    h.opts.hold_poll = Duration::from_secs(1);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.set_state(KEY, "not json");
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 72, "[claude] Assign: demo#72"),
    );
    paused_until("held for an unreadable hold", || {
        held(&h, "w1").is_some_and(|x| x.id.is_none() && x.queued == 1)
    })
    .await;
    h.bus.set_state(KEY, &holds(None, &[]));
    paused_until("held by the fleet hold", || {
        held(&h, "w1").is_some_and(|x| x.id == Some(1))
    })
    .await;
    settle(Duration::from_secs(5)).await;
    assert!(h.calls("codex").is_empty());
    assert!(h.bus.events(a).is_empty());
    h.bus.clear_state(KEY);
    paused_until("acked once cleared", || h.bus.events(a) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);
    stop_paused(tx, j).await;
}

/// A turn killed on a held seat spends no delivery: its note is neither naked nor
/// counted as a failure, and runs again only once the hold clears.
#[tokio::test(start_paused = true)]
async fn a_killed_turn_on_a_held_seat_waits_for_the_clear() {
    let mut h = harness();
    h.opts.hold_poll = Duration::from_secs(1);
    let pid = h.calls.join("pid");
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" -eq 1 ]; then echo $$ > '{p}.new' && mv '{p}.new' '{p}'; while :; do sleep 0.05; done; fi\ncat '{f}'",
            p = pid.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 73, "[claude] Assign: demo#73"),
    );
    paused_until("the first turn running", || pid.exists()).await;
    h.bus.set_state(KEY, &holds(None, &["w1"]));
    assert_eq!(unsafe { libc::kill(pid_in(&pid), libc::SIGKILL) }, 0);
    paused_until("the hold advertised with the note", || {
        held(&h, "w1").is_some_and(|x| x.queued == 1)
    })
    .await;
    settle(Duration::from_secs(10)).await;
    assert!(h.bus.events(a).is_empty(), "{:?}", h.bus.events(a));
    assert_eq!(h.calls("codex").len(), 1, "not run again while held");
    h.bus.clear_state(KEY);
    paused_until("acked after the clear", || h.bus.events(a) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    assert!(
        h.bus.sent_containing("Dead letter").is_empty(),
        "no failure counted"
    );
    stop_paused(tx, j).await;
}

/// A `closed` note for a held seat neither stops nor ends anything until the clear: a
/// later note of the task is looked at after it, as without the hold.
#[tokio::test(start_paused = true)]
async fn an_ending_note_waits_and_keeps_its_place() {
    let mut h = harness();
    h.opts.hold_poll = Duration::from_secs(1);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 74, "[claude] Assign: demo#74"),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-74");
    assert!(dir.exists());
    h.bus.set_state(KEY, &holds(None, &["w1"]));
    settle(Duration::from_secs(2)).await;
    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 74, "[claude] Closed: demo#74"),
    );
    let again = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 74, "[claude] Assign: demo#74 again"),
    );
    paused_until("both kept", || {
        held(&h, "w1").is_some_and(|x| x.queued == 2)
    })
    .await;
    settle(Duration::from_secs(5)).await;
    assert!(dir.exists(), "no removal while held");
    assert!(h.bus.events(c).is_empty() && h.bus.events(again).is_empty());
    h.bus.clear_state(KEY);
    paused_until("both settled", || {
        h.bus.events(c) == [Ev::Ack] && h.bus.events(again) == [Ev::Ack]
    })
    .await;
    // The end came first, so the later assign made a new turn instead of a drop.
    assert_eq!(h.calls("codex").len(), 2);
    assert!(h.bus.sent_containing("dropped duplicate").is_empty());
    stop_paused(tx, j).await;
}

/// While reading the dispatch hold fails (via `break_read`), non-controller seats fail
/// closed and stay held, whereas the controller remains exempt and runs its deliveries; once
/// `fix_read` restores readable state, the held worker delivery runs and acks.
async fn assert_fail_closed_with_controller_exempt(
    issue: u64,
    expected_reason: &str,
    break_read: impl FnOnce(&FakeBus),
    fix_read: impl FnOnce(&FakeBus),
) {
    let (h, cfg) = controller_harness();
    break_read(&h.bus);
    let (tx, j) = h.start_with(&cfg, &["w1", "claude"]);
    let w1_seq = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            issue,
            &format!("[claude] Assign: demo#{issue}"),
        ),
    );
    let ctrl_seq = h.bus.push(
        "claude",
        Note::new(
            seat("coord"),
            seat("claude"),
            Kind::Note,
            "[coord] Alert: check hold",
        ),
    );
    paused_until("controller served while worker held", || {
        h.bus.events(ctrl_seq) == [Ev::Ack]
            && held(&h, "w1").is_some_and(|x| x.id.is_none() && x.queued == 1)
    })
    .await;
    settle(Duration::from_secs(5)).await;
    let x = held(&h, "w1").unwrap();
    assert!(x.id.is_none(), "{x:?}");
    assert!(x.reason.contains(expected_reason), "{x:?}");
    assert_eq!(h.calls("claude").len(), 1, "controller ran its delivery");
    assert!(served(&h, "claude") && held(&h, "claude").is_none());
    assert!(h.calls("codex").is_empty(), "worker held while read fails");
    assert!(h.bus.events(w1_seq).is_empty());
    assert!(
        h.bus.progressed(w1_seq),
        "worker kept delivery alive while held"
    );

    fix_read(&h.bus);
    paused_until("worker acked after hold recovered", || {
        h.bus.events(w1_seq) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);
    paused_until("worker hold cleared from heartbeat", || {
        served(&h, "w1") && held(&h, "w1").is_none()
    })
    .await;
    stop_paused(tx, j).await;
}

/// An unreadable hold record in hub state holds non-controller seats, while the controller
/// seat remains exempt so it can still receive deliveries and clear the hold.
#[tokio::test(start_paused = true)]
async fn an_unreadable_hold_exempts_the_controller_while_holding_other_seats() {
    assert_fail_closed_with_controller_exempt(
        75,
        "dispatch.hold:",
        |bus| bus.set_state(KEY, "not json"),
        |bus| bus.clear_state(KEY),
    )
    .await;
}

/// A hub/bus error when reading the dispatch hold fails closed for non-controller seats
/// while keeping the controller exempt; once hub state answers again, held deliveries run.
#[tokio::test(start_paused = true)]
async fn a_bus_error_reading_the_hold_holds_other_seats_and_exempts_the_controller() {
    assert_fail_closed_with_controller_exempt(
        76,
        "the dispatch hold could not be read",
        |bus| bus.set_state_down(true),
        |bus| bus.set_state_down(false),
    )
    .await;
}
