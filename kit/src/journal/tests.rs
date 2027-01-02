use serde_json::{Value, json};

use super::*;
use crate::clock::ScriptedClock;
use crate::hub::memory::MemoryHub;
use crate::{Answer, Clock, Draft, Message, Place, Seat};

mod aged;
mod inputs;
mod regressions;
mod replay;
mod watch;

const NOTE: &str = "note.control.desk";

fn desk() -> Seat {
    Seat::from_key("control.desk").unwrap()
}

fn hand(lane: &str, tag: &str) -> Effect {
    Effect::Hand {
        lane: lane.into(),
        tag: tag.into(),
        body: Value::Null,
    }
}

async fn lane(hub: &MemoryHub, key: &str) -> Lane {
    let worker = Arc::new(hub.connect("worker"));
    Lane::open(worker, "worker", key).await.unwrap()
}

fn event(n: u64) -> Effect {
    Effect::Publish(Draft::new("evt.worker.made", json!(n)))
}

#[tokio::test]
async fn an_owner_whose_lane_moved_on_writes_and_sends_nothing() {
    let (hub, _) = MemoryHub::scripted();
    let old = lane(&hub, "a").await;
    old.commit(&1, vec![]).await.unwrap();
    let new = lane(&hub, "a").await;
    // What another lane hands over moves nobody on.
    let out = vec![hand("a", "t")];
    lane(&hub, "b").await.commit(&0, out).await.unwrap();
    new.commit(&2, vec![]).await.unwrap();
    let refused = old.commit(&3, vec![event(3)]).await;
    assert!(
        matches!(refused, Err(HubError::Conflict { .. })),
        "{refused:?}"
    );
    assert!(hub.stored().is_empty());
    assert_eq!(lane(&hub, "a").await.state::<u64>().unwrap(), 2);
    let handed = new.cause().await.unwrap();
    assert!(matches!(handed, Some(Cause::Handed { .. })), "{handed:?}");
}

#[tokio::test]
async fn a_held_entry_holds_its_lane_until_it_is_done() {
    let (hub, _) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    let both = vec![hand("a", "first"), hand("a", "second")];
    a.commit(&(), both).await.unwrap();
    a.hold("no way on").await.unwrap();
    let a = lane(&hub, "a").await;
    assert_eq!(a.held().as_deref(), Some("no way on"));
    for tag in ["first", "second"] {
        let Some(Cause::Handed { tag: got, .. }) = a.cause().await.unwrap() else {
            panic!("{tag}")
        };
        assert_eq!(got, tag);
        a.done().await.unwrap();
        assert_eq!(a.held(), None);
    }
    assert_eq!(a.cause().await.unwrap(), None);
}

#[tokio::test]
async fn a_wake_keeps_its_time_and_a_later_one_of_its_tag_replaces_it() {
    let (hub, clock) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    let start = clock.now();
    let wake = |minutes| Effect::Wake {
        tag: "t".into(),
        at: start + chrono::Duration::minutes(minutes),
    };
    let mut waiting = Box::pin(a.wait());
    assert!(futures::poll!(&mut waiting).is_pending());
    // Set while it waits.
    a.commit(&(), vec![wake(1)]).await.unwrap();
    a.commit(&(), vec![wake(2)]).await.unwrap();
    clock.advance(chrono::Duration::minutes(1));
    assert!(futures::poll!(&mut waiting).is_pending());
    clock.advance(chrono::Duration::minutes(1));
    waiting.await.unwrap();
    let woken = Some(Cause::Wake { tag: "t".into() });
    assert_eq!(a.cause().await.unwrap(), woken);
    a.done().await.unwrap();
    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
}

#[tokio::test]
async fn a_watch_gives_each_change_and_a_deletion() {
    let (hub, _) = MemoryHub::scripted();
    let (a, other) = (lane(&hub, "a").await, hub.connect("other"));
    let name = "doc.other.seen";
    let watch = Effect::Watch {
        tag: "t".into(),
        doc: name.into(),
    };
    a.commit(&(), vec![watch]).await.unwrap();
    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
    let first = other.doc_create(name, json!(1)).await.unwrap();
    let changed = async || {
        a.wait().await.unwrap();
        let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
            panic!("no change")
        };
        a.done().await.unwrap();
        doc
    };
    assert_eq!(changed().await.value, json!(1));
    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
    other.doc_delete(name, first).await.unwrap();
    assert!(changed().await.is_deleted());
    other.doc_create(name, json!(2)).await.unwrap();
    assert_eq!(changed().await.value, json!(2));
}

#[tokio::test]
async fn an_ask_that_nobody_may_answer_comes_back_at_its_time() {
    let (hub, clock) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    let until = clock.now() + chrono::Duration::minutes(1);
    let request = Draft::new("req.other.work", Value::Null);
    let ask = Effect::Ask { request, until };
    let sent = a.commit(&(), vec![ask]).await.unwrap();
    let mut waiting = Box::pin(a.wait());
    assert!(futures::poll!(&mut waiting).is_pending());
    clock.set(until);
    waiting.await.unwrap();
    let id = sent[0].id.clone();
    let (ask, answer) = (id.clone(), Answer::NoAnswer { id });
    assert_eq!(
        a.cause().await.unwrap(),
        Some(Cause::Answer { ask, answer })
    );
}

#[tokio::test]
async fn an_effect_that_the_hub_never_takes_is_not_committed() {
    let (hub, clock) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    let draft = |kind: &str| Draft::new(kind, Value::Null);
    let nobody = Seat::Control {
        name: "not a seat".into(),
    };
    let large = "x".repeat(crate::hub::nats::MAX_MESSAGE_BYTES);
    let ask = |draft, minutes| Effect::Ask {
        request: draft,
        until: clock.now() + chrono::Duration::minutes(minutes),
    };
    let note = |to, note| Effect::Note { to, note };
    let watch = Effect::Watch {
        tag: "t".into(),
        doc: "evt.other.x".into(),
    };
    for bad in [
        Effect::Publish(draft("note.x")),
        // The hub would take it for what it has under that id.
        Effect::Publish(draft("evt.worker.made").id("one")),
        note(desk(), draft("note.x").id("one")),
        ask(draft("req.other.work").id("not an id"), 1),
        Effect::Publish(draft("evt.worker.made").expected_events_tail(0)),
        Effect::Publish(Draft::new("evt.worker.made", json!(large))),
        note(nobody, draft("note.x")),
        note(desk(), draft("evt.worker.made")),
        note(desk(), Draft::new("note.x", json!(large))),
        ask(draft("evt.worker.made"), 1),
        ask(draft("req.other.work"), 6),
        ask(Draft::new("req.other.work", json!(large)), 1),
        hand("not a key", "t"),
        watch,
    ] {
        let refused = a.commit(&1, vec![bad.clone()]).await;
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{bad:?}");
    }
    // Two asks of one id, in one commit and over two.
    let one = || ask(draft("req.other.work").id("one"), 1);
    let both = a.commit(&1, vec![one(), one()]).await;
    assert!(matches!(both, Err(HubError::Invalid(_))), "{both:?}");
    assert!(hub.writes().is_empty());
    a.commit(&1, vec![one()]).await.unwrap();
    let second = a.commit(&2, vec![one()]).await;
    assert!(matches!(second, Err(HubError::Invalid(_))), "{second:?}");
}

/// The limit of a request is that of what is sent, with its deadline and reply subject.
#[tokio::test]
async fn a_request_of_just_the_hubs_limit_is_committed() {
    use crate::hub::nats::{MAX_MESSAGE_BYTES, NKEY, stamp_request};
    let (hub, clock) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    let until = clock.now() + chrono::Duration::minutes(5);
    let request = |size| Draft::new("req.other.work", json!("x".repeat(size))).id("one");
    let (env, body) = request(0).stamp("worker", &clock);
    let place = Place::new("", 0);
    let mut sent = Message { env, body, place };
    stamp_request(&mut sent, &"U".repeat(NKEY), until);
    let room = MAX_MESSAGE_BYTES - sent.encode().len();
    let ask = |size| Effect::Ask {
        request: request(size),
        until,
    };
    let over = a.commit(&(), vec![ask(room + 1)]).await;
    assert!(matches!(over, Err(HubError::Invalid(_))), "{over:?}");
    a.commit(&(), vec![ask(room)]).await.unwrap();
}

#[tokio::test]
async fn what_another_lane_hands_over_ends_a_wait() {
    let (hub, _) = MemoryHub::scripted();
    let (a, b) = (lane(&hub, "a").await, lane(&hub, "b").await);
    for tag in ["first", "second"] {
        let mut waiting = Box::pin(a.wait());
        assert!(futures::poll!(&mut waiting).is_pending());
        // A write of its own does not end it.
        a.commit(&1, vec![]).await.unwrap();
        assert!(futures::poll!(&mut waiting).is_pending());
        b.commit(&(), vec![hand("a", tag)]).await.unwrap();
        waiting.await.unwrap();
        let cause = a.cause().await.unwrap();
        assert!(matches!(cause, Some(Cause::Handed { tag: t, .. }) if t == tag));
        a.done().await.unwrap();
    }
}

#[tokio::test]
async fn a_deletion_while_the_watch_opens_is_given() {
    let (hub, _) = MemoryHub::scripted();
    let (a, other) = (lane(&hub, "a").await, hub.connect("other"));
    let name = "doc.other.seen";
    let first = other.doc_create(name, json!(1)).await.unwrap();
    let (tag, doc) = ("t".into(), name.into());
    let watch = Effect::Watch { tag, doc };
    a.commit(&(), vec![watch]).await.unwrap();
    a.wait().await.unwrap();
    a.done().await.unwrap();
    let read = hub.gate(&format!("get:{name}"));
    let mut waiting = Box::pin(a.wait());
    assert!(futures::poll!(&mut waiting).is_pending());
    read.reached().await;
    other.doc_delete(name, first).await.unwrap();
    read.open();
    waiting.await.unwrap();
    let cause = a.cause().await.unwrap();
    assert!(matches!(cause, Some(Cause::Changed { doc, .. }) if doc.is_deleted()));
}

/// The owner sweeps once more after the acknowledgement: no later open is needed.
#[tokio::test]
async fn a_closed_lane_goes_once_its_message_is_acknowledged() {
    let (hub, _) = MemoryHub::scripted();
    let worker = hub.connect("worker");
    let filters = ["evt.feed.go".to_owned()];
    let mut given = worker.consume("worker", &filters).await.unwrap();
    let go = Draft::new("evt.feed.go", Value::Null);
    hub.connect("feed").publish(go).await.unwrap();
    let d = futures::StreamExt::next(&mut given).await.unwrap().unwrap();
    let a = lane(&hub, "a").await;
    assert!(a.take(d.message.as_ref().unwrap()).await.unwrap());
    a.done().await.unwrap();
    a.close().await.unwrap();
    assert!(!a.sweep().await.unwrap());
    // Given again, it is known.
    assert!(!a.take(d.message.as_ref().unwrap()).await.unwrap());
    d.ack().await.unwrap();
    assert!(a.sweep().await.unwrap());
    assert!(lanes(&worker, "worker").await.unwrap().is_empty());
}

/// The lane that took a hand is over before the one that gave it knows that it was sent.
#[tokio::test]
async fn a_lane_that_is_over_knows_a_hand_for_as_long_as_it_can_come_again() {
    let (hub, _) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    a.commit(&1, vec![hand("b", "t")]).await.unwrap();
    // The process of `a` ends here: no write of it says that the hand is sent.
    drop(a);
    let b = lane(&hub, "b").await;
    assert!(b.cause().await.unwrap().is_some());
    b.close().await.unwrap();
    b.done().await.unwrap();
    assert!(!b.sweep().await.unwrap());
    lane(&hub, "a").await;
    assert_eq!(b.cause().await.unwrap(), None);
    assert!(b.sweep().await.unwrap());
    lane(&hub, "a").await;
    assert_eq!(
        lanes(&hub.connect("worker"), "worker").await.unwrap(),
        ["a"]
    );
}
