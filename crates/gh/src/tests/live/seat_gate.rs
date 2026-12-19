//! hgl-ai#2471: a seat holds no forge credential, so its `build gate` is a request the
//! coordinator answers. The coordinator's gate is scripted; the hub is a live
//! `nats-server`. Every wait is for the key the other side writes.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use hgl_ai_bus::StateWatch;
use hgl_ai_proto::{GATE_ANSWER_PREFIX, GATE_ASK_PREFIX};

use super::*;
use crate::builds::VerdictState;
use crate::builds::seat::{self, Ask, Gate, KEEP, Round, Row, WATCHDOG};

/// What the coordinator's gate says, and how often it was asked.
struct Scripted {
    reply: Mutex<Option<crate::Result<Round>>>,
    asked: AtomicUsize,
    seen: Mutex<Vec<(Seat, Ask)>>,
}

impl Scripted {
    fn saying(reply: crate::Result<Round>) -> Scripted {
        Scripted {
            reply: Mutex::new(Some(reply)),
            asked: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl Gate for Scripted {
    async fn round(&self, _bus: &Bus, seat: &Seat, ask: &Ask) -> crate::Result<Round> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push((seat.clone(), ask.clone()));
        self.reply
            .lock()
            .unwrap()
            .take()
            .expect("one answer was scripted")
    }
}

fn round() -> Round {
    Round {
        lines: "builds asked: 20261219-100838-fd3b37\n".into(),
        rows: vec![Row {
            title: "hgl-ai #2470 head 0123456789ab on main ba802a95d8c1".into(),
            states: vec![
                (
                    "v3".into(),
                    VerdictState::Pass("20261219-100838-fd3b37".into()),
                ),
                (
                    "v3-hub".into(),
                    VerdictState::Building("on linux192".into()),
                ),
                ("mac".into(), VerdictState::Missing(None)),
            ],
        }],
        stopped: None,
        awaiting_refill: false,
        order: Vec::new(),
    }
}

/// A generous watchdog: the tests wait on the keys the coordinator writes.
fn far() -> tokio::time::Instant {
    tokio::time::Instant::now() + WATCHDOG
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

async fn next_change(w: &mut StateWatch) -> String {
    w.next().await.expect("the watch is open").unwrap()
}

/// Start `ask` and wait until its key is on the hub.
async fn asking(
    h: &Hub,
    seat: &str,
    pr: u64,
) -> (tokio::task::JoinHandle<crate::Result<Round>>, String) {
    let watcher = bus(h).await;
    let mut asks = watcher
        .state_watch(&[&format!("{GATE_ASK_PREFIX}>")])
        .await
        .unwrap();
    let (asker, seat) = (bus(h).await, Seat::new(seat).unwrap());
    let task = tokio::spawn(async move { seat::ask(&asker, &seat, "hgl-ai", pr, far()).await });
    let key = next_change(&mut asks).await;
    (task, key)
}

#[tokio::test]
async fn a_seat_asks_and_the_coordinators_round_comes_back() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let (task, key) = asking(&h, "w44", 2470).await;
    assert!(key.starts_with("gate.ask.w44."), "{key}");
    let ports = Scripted::saying(Ok(round()));
    assert_eq!(seat::look(&coordinator, &ports, now()).await.unwrap(), 1);
    assert_eq!(task.await.unwrap().unwrap(), round());
    // What the coordinator was asked: the seat's own words, and nothing of its credential.
    let seen = ports.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0.as_str(), "w44");
    assert_eq!(
        seen[0].1,
        Ask {
            v: 1,
            repo: "hgl-ai".into(),
            pr: 2470
        }
    );
}

#[tokio::test]
async fn an_ask_is_answered_once_and_both_keys_are_swept_after_the_seat_reads() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let (task, ask_key) = asking(&h, "w44", 7).await;
    let answer_key = ask_key.replacen(GATE_ASK_PREFIX, GATE_ANSWER_PREFIX, 1);
    let ports = Scripted::saying(Ok(round()));
    seat::look(&coordinator, &ports, now()).await.unwrap();
    task.await.unwrap().unwrap();
    // The seat deleted its ask. The first look may already have swept the answer (it
    // read it first), so only the end state is fixed.
    assert!(coordinator.state_get(&ask_key).await.unwrap().is_none());
    // A restart or a second coordinator looks again: nothing is asked of the gate twice,
    // and the answer nobody waits for is gone.
    assert_eq!(seat::look(&coordinator, &ports, now()).await.unwrap(), 0);
    assert_eq!(ports.asked.load(Ordering::SeqCst), 1);
    assert!(coordinator.state_get(&answer_key).await.unwrap().is_none());
}

#[tokio::test]
async fn an_ask_already_answered_is_not_asked_of_the_gate_again() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let seat = Seat::new("w44").unwrap();
    let id = "20261219-100000-abcdef";
    a.state_create(
        &seat::ask_key(&seat, id),
        r#"{"v":1,"repo":"hgl-ai","pr":9}"#,
    )
    .await
    .unwrap();
    // Another coordinator answered between this one's read and its own answer.
    let first = Scripted::saying(Ok(round()));
    assert_eq!(seat::look(&a, &first, now()).await.unwrap(), 1);
    let second = Scripted::saying(Err(crate::invalid("never asked")));
    assert_eq!(seat::look(&b, &second, now()).await.unwrap(), 0);
    assert_eq!(second.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_gate_that_cannot_be_read_is_a_refusal_the_seat_reads() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let (task, _) = asking(&h, "w51", 12).await;
    let ports = Scripted::saying(Err(crate::invalid(
        "hgl-ai #12 is not open; token ghp_0123456789abcdefghijklmnopqrstuvwxyz0123",
    )));
    seat::look(&coordinator, &ports, now()).await.unwrap();
    let e = task.await.unwrap().unwrap_err().to_string();
    assert!(e.contains("the coordinator refused"), "{e}");
    assert!(e.contains("is not open"), "{e}");
    assert!(!e.contains("ghp_0123"), "a credential is redacted: {e}");
}

#[tokio::test]
async fn an_unreadable_ask_is_refused_and_a_foreign_key_is_dropped() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let seat = Seat::new("w44").unwrap();
    let id = "20261219-100000-abcdef";
    coordinator
        .state_create(
            &seat::ask_key(&seat, id),
            r#"{"v":1,"repo":"hgl-ai","pr":"x"}"#,
        )
        .await
        .unwrap();
    coordinator
        .state_create(&format!("{GATE_ASK_PREFIX}not-an-ask"), "{}")
        .await
        .unwrap();
    let ports = Scripted::saying(Err(crate::invalid("never asked")));
    assert_eq!(seat::look(&coordinator, &ports, now()).await.unwrap(), 1);
    assert_eq!(ports.asked.load(Ordering::SeqCst), 0);
    let answer = coordinator
        .state_get(&seat::answer_key(&seat, id))
        .await
        .unwrap()
        .expect("an answer")
        .value;
    assert!(answer.contains("unreadable"), "{answer}");
    assert!(
        coordinator
            .state_get(&format!("{GATE_ASK_PREFIX}not-an-ask"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn an_ask_nobody_waits_for_any_longer_is_not_answered() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let seat = Seat::new("w44").unwrap();
    let id = "20261219-100000-abcdef";
    let key = seat::ask_key(&seat, id);
    coordinator
        .state_create(&key, r#"{"v":1,"repo":"hgl-ai","pr":3}"#)
        .await
        .unwrap();
    let ports = Scripted::saying(Ok(round()));
    // The clock is the look's argument: no waiting in the test.
    assert_eq!(
        seat::look(&coordinator, &ports, now() + KEEP + 60)
            .await
            .unwrap(),
        0
    );
    assert_eq!(ports.asked.load(Ordering::SeqCst), 0);
    assert!(coordinator.state_get(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn serve_answers_an_ask_made_while_it_runs_and_one_made_before() {
    let Some(h) = hub() else { return };
    let watcher = bus(&h).await;
    let mut asks = watcher
        .state_watch(&[&format!("{GATE_ASK_PREFIX}>")])
        .await
        .unwrap();
    let seat_before = Seat::new("w10").unwrap();
    // An ask made before the coordinator is up.
    let early = tokio::spawn({
        let b = bus(&h).await;
        async move { seat::ask(&b, &seat_before, "hgl-ai", 1, far()).await }
    });
    next_change(&mut asks).await;
    struct Always;
    impl Gate for Always {
        async fn round(&self, _: &Bus, _: &Seat, _: &Ask) -> crate::Result<Round> {
            Ok(round())
        }
    }
    let serving = tokio::spawn({
        let b = bus(&h).await;
        async move { seat::serve(&b, &Always).await }
    });
    assert_eq!(early.await.unwrap().unwrap(), round());
    let late = Seat::new("w11").unwrap();
    let b = bus(&h).await;
    let got = seat::ask(&b, &late, "hgl-ai", 2, far()).await.unwrap();
    assert_eq!(got, round());
    serving.abort();
}

/// Write a value to `HGL_STATE` as the hub would hold it from any writer: raw bytes.
async fn put_raw(h: &Hub, key: &str, value: &[u8]) {
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let kv = js.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
    kv.put(key, value.to_vec().into()).await.unwrap();
}

async fn answer_of(bus: &Bus, seat: &Seat, id: &str) -> String {
    bus.state_get(&seat::answer_key(seat, id))
        .await
        .unwrap()
        .expect("an answer")
        .value
}

#[tokio::test]
async fn a_poison_ask_does_not_stop_the_asks_after_it() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let (bad, good) = (Seat::new("w01").unwrap(), Seat::new("w02").unwrap());
    let (bad_id, good_id) = ("20261219-100000-aaaaaa", "20261219-100000-bbbbbb");
    // Bytes that are no text: the coordinator cannot read the ask at all.
    put_raw(&h, &seat::ask_key(&bad, bad_id), &[0xff, 0xfe, 0x00]).await;
    coordinator
        .state_create(
            &seat::ask_key(&good, good_id),
            r#"{"v":1,"repo":"hgl-ai","pr":5}"#,
        )
        .await
        .unwrap();
    let ports = Scripted::saying(Ok(round()));
    assert_eq!(seat::look(&coordinator, &ports, now()).await.unwrap(), 1);
    assert_eq!(ports.asked.load(Ordering::SeqCst), 1);
    assert!(
        answer_of(&coordinator, &good, good_id)
            .await
            .contains("rows")
    );
    assert!(
        coordinator
            .state_exists(&seat::ask_key(&good, good_id))
            .await
            .unwrap()
    );
    // The unreadable ask is dropped, not left to stop every later look.
    assert!(
        !coordinator
            .state_exists(&seat::ask_key(&bad, bad_id))
            .await
            .unwrap()
    );
    assert_eq!(seat::look(&coordinator, &ports, now()).await.unwrap(), 0);
}

#[tokio::test]
async fn an_ask_that_names_what_no_ask_may_is_refused_before_the_gate_sees_it() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let seat = Seat::new("w44").unwrap();
    let id = "20261219-100000-abcdef";
    let owner = Seat::new("owner").unwrap();
    let builder = Seat::new("builder-linux192").unwrap();
    let asks = [
        (
            &seat,
            "20261219-100000-000001",
            r#"{"v":1,"repo":"../x","pr":4}"#,
        ),
        (
            &seat,
            "20261219-100000-000002",
            r#"{"v":1,"repo":"hgl-ai","pr":0}"#,
        ),
        (
            &seat,
            "20261219-100000-000003",
            r#"{"v":2,"repo":"hgl-ai","pr":4}"#,
        ),
        (&owner, id, r#"{"v":1,"repo":"hgl-ai","pr":4}"#),
        (&builder, id, r#"{"v":1,"repo":"hgl-ai","pr":4}"#),
    ];
    for (who, id, body) in asks {
        coordinator
            .state_create(&seat::ask_key(who, id), body)
            .await
            .unwrap();
    }
    let ports = Scripted::saying(Err(crate::invalid("never asked")));
    assert_eq!(
        seat::look(&coordinator, &ports, now()).await.unwrap(),
        asks.len()
    );
    assert_eq!(ports.asked.load(Ordering::SeqCst), 0);
    for (who, id, _) in asks {
        let answer = answer_of(&coordinator, who, id).await;
        assert!(answer.contains("refused"), "{who}: {answer}");
    }
}

#[tokio::test]
async fn a_conflicting_answer_is_not_counted_as_one_given() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let seat = Seat::new("w44").unwrap();
    let id = "20261219-100000-abcdef";
    coordinator
        .state_create(
            &seat::ask_key(&seat, id),
            r#"{"v":1,"repo":"hgl-ai","pr":3}"#,
        )
        .await
        .unwrap();
    // Another coordinator answers while this one is in the gate.
    struct Beaten<'a>(&'a Bus);
    impl Gate for Beaten<'_> {
        async fn round(&self, _: &Bus, seat: &Seat, _: &Ask) -> crate::Result<Round> {
            self.0
                .state_create(
                    &seat::answer_key(seat, "20261219-100000-abcdef"),
                    r#"{"v":1,"refused":"first"}"#,
                )
                .await?;
            Ok(round())
        }
    }
    let rival = bus(&h).await;
    assert_eq!(
        seat::look(&coordinator, &Beaten(&rival), now())
            .await
            .unwrap(),
        0
    );
    assert!(answer_of(&coordinator, &seat, id).await.contains("first"));
}

#[tokio::test]
async fn a_coordinator_that_does_not_answer_is_not_ready_and_the_ask_is_withdrawn() {
    let Some(h) = hub() else { return };
    let seat = Seat::new("w44").unwrap();
    let watcher = bus(&h).await;
    let mut asks = watcher
        .state_watch(&[&format!("{GATE_ASK_PREFIX}>")])
        .await
        .unwrap();
    // The deadline is already behind: the wait ends at once, with no answer to wait for.
    let past = tokio::time::Instant::now();
    let e = seat::ask(&watcher, &seat, "hgl-ai", 8, past)
        .await
        .unwrap_err();
    assert!(matches!(e, crate::Error::Locked(_)), "{e}");
    // The ask was made, and then taken back.
    let key = next_change(&mut asks).await;
    assert!(key.starts_with("gate.ask.w44."), "{key}");
    assert!(!watcher.state_exists(&key).await.unwrap());
}

#[tokio::test]
async fn a_sweep_deletes_what_outlived_its_use_and_keeps_what_is_waited_for() {
    let Some(h) = hub() else { return };
    let coordinator = bus(&h).await;
    let seat = Seat::new("w44").unwrap();
    let (stale, orphan, live) = (
        "20261219-100000-000001",
        "20261219-100000-000002",
        "20261219-100000-000003",
    );
    let ask = r#"{"v":1,"repo":"hgl-ai","pr":3}"#;
    coordinator
        .state_create(&seat::ask_key(&seat, stale), ask)
        .await
        .unwrap();
    // An answer whose ask the seat has deleted.
    coordinator
        .state_create(&seat::answer_key(&seat, orphan), r#"{"v":1,"refused":"x"}"#)
        .await
        .unwrap();
    // An ask and its answer, the seat not yet having read it.
    coordinator
        .state_create(&seat::ask_key(&seat, live), ask)
        .await
        .unwrap();
    coordinator
        .state_create(&seat::answer_key(&seat, live), r#"{"v":1,"refused":"x"}"#)
        .await
        .unwrap();
    // The clock is the sweep's argument: one at the present, one past KEEP.
    seat::sweep(&coordinator, now()).await.unwrap();
    assert!(
        coordinator
            .state_exists(&seat::ask_key(&seat, stale))
            .await
            .unwrap()
    );
    assert!(
        !coordinator
            .state_exists(&seat::answer_key(&seat, orphan))
            .await
            .unwrap()
    );
    assert!(
        coordinator
            .state_exists(&seat::ask_key(&seat, live))
            .await
            .unwrap()
    );
    assert!(
        coordinator
            .state_exists(&seat::answer_key(&seat, live))
            .await
            .unwrap()
    );
    seat::sweep(&coordinator, now() + KEEP + 60).await.unwrap();
    for id in [stale, live] {
        assert!(
            !coordinator
                .state_exists(&seat::ask_key(&seat, id))
                .await
                .unwrap()
        );
    }
    // Its ask gone, the answer goes with the same sweep or the next.
    seat::sweep(&coordinator, now() + KEEP + 60).await.unwrap();
    assert!(
        !coordinator
            .state_exists(&seat::answer_key(&seat, live))
            .await
            .unwrap()
    );
}
