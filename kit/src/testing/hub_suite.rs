//! One suite for every implementation of [`Hub`]: the hub in memory in the unit tier and
//! the hub on NATS in the integration tier run the same checks. Each check waits on the
//! hub's own events; none waits on real time.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;

use crate::hub::memory::MemoryHub;
use crate::hub::{Answer, Deliveries, Delivery, Draft, Hub, HubError, Revision, SendReceipt};
use crate::{Clock, ScriptedClock};

/// A hub to run the suite on. Its identities have the rights that follow the names, and
/// these rows: `noter` writes notes; `asker` sends `req.answerer.add`, `asker2`
/// `req.late.x` and `asker3` `req.due.x`; `per-host` is a unit on every host, which
/// writes `evt.roles.>`.
#[async_trait]
pub trait Fixture: Send + Sync {
    async fn connect(&self, identity: &str) -> Arc<dyn Hub>;
    /// The clock that the hub's connections wait on.
    fn clock(&self) -> &ScriptedClock;
}

/// The suite on the hub in memory.
pub struct Memory {
    hub: MemoryHub,
    clock: ScriptedClock,
}

impl Default for Memory {
    fn default() -> Self {
        let (hub, clock) = MemoryHub::scripted();
        hub.grant("noter", "note.>");
        hub.only("req.answerer.add", &["asker"]);
        hub.only("req.late.x", &["asker2"]);
        hub.only("req.due.x", &["asker3"]);
        hub.grant("per-host", "evt.roles.>");
        hub.unit("per-host", "per-host", true);
        Self { hub, clock }
    }
}

#[async_trait]
impl Fixture for Memory {
    async fn connect(&self, identity: &str) -> Arc<dyn Hub> {
        Arc::new(self.hub.connect(identity))
    }

    fn clock(&self) -> &ScriptedClock {
        &self.clock
    }
}

/// Every check, in order, each on names of its own.
pub async fn run(f: &dyn Fixture) {
    stamps_the_envelope(f).await;
    publishes_once_for_an_id(f).await;
    gives_each_message_its_place(f).await;
    gives_again_what_is_not_acknowledged(f).await;
    keeps_what_a_durable_acknowledged(f).await;
    delivers_a_note_to_its_seat(f).await;
    answers_a_request(f).await;
    a_request_with_no_answer_is_asked_again(f).await;
    fetches_a_message_by_id(f).await;
    keeps_documents_at_revisions(f).await;
    watches_a_document(f).await;
    refuses_what_the_names_do_not_grant(f).await;
    refuses_what_no_reader_reads(f).await;
    keeps_a_deadline_in_whole_seconds(f).await;
}

async fn next(d: &mut Deliveries) -> Delivery {
    d.next().await.expect("a delivery").expect("no hub error")
}

fn event(kind: &str, n: u64) -> Draft {
    Draft::new(kind, json!({ "n": n }))
}

pub async fn stamps_the_envelope(f: &dyn Fixture) {
    let hub = f.connect("stamp").await;
    let p = hub.publish(event("evt.stamp.done", 1)).await.unwrap();
    let mut d = hub.consume("c", &["evt.stamp.>".into()]).await.unwrap();
    let got = next(&mut d).await;
    let m = got.message.as_ref().unwrap().clone();
    assert_eq!(m.env.id, p.id);
    assert_eq!(m.env.kind, "evt.stamp.done");
    assert_eq!(m.env.v, 1);
    assert_eq!(m.env.sender, "stamp");
    assert_eq!(m.env.time, f.clock().now());
    assert_eq!(m.body, json!({ "n": 1 }));
    assert_eq!(m.place, p.place);
    got.ack().await.unwrap();
}

pub async fn publishes_once_for_an_id(f: &dyn Fixture) {
    let hub = f.connect("once").await;
    let first = hub.publish(event("evt.once.x", 1).id("e1")).await.unwrap();
    let again = hub.publish(event("evt.once.x", 2).id("e1")).await.unwrap();
    assert!(!first.duplicate);
    assert!(again.duplicate);
    assert_eq!(again.place, first.place);
    hub.publish(event("evt.once.x", 3).id("e2")).await.unwrap();
    let mut d = hub.consume("c", &["evt.once.>".into()]).await.unwrap();
    let a = next(&mut d).await;
    assert_eq!(a.message.as_ref().unwrap().body["n"], 1);
    a.ack().await.unwrap();
    let b = next(&mut d).await;
    assert_eq!(b.message.as_ref().unwrap().env.id, "e2");
    b.ack().await.unwrap();
}

pub async fn gives_each_message_its_place(f: &dyn Fixture) {
    let hub = f.connect("order").await;
    let mut places = Vec::new();
    for n in 0..3 {
        places.push(hub.publish(event("evt.order.x", n)).await.unwrap().place);
    }
    assert!(places.windows(2).all(|w| w[0] < w[1]));
    let mut d = hub.consume("c", &["evt.order.>".into()]).await.unwrap();
    for place in places {
        let got = next(&mut d).await;
        assert_eq!(got.place(), &place);
        got.ack().await.unwrap();
    }
}

pub async fn gives_again_what_is_not_acknowledged(f: &dyn Fixture) {
    let hub = f.connect("again").await;
    let p = hub.publish(event("evt.again.x", 1)).await.unwrap();
    let mut d = hub.consume("c", &["evt.again.>".into()]).await.unwrap();
    next(&mut d).await.nak(Duration::ZERO).await.unwrap();
    let got = next(&mut d).await;
    assert_eq!(got.place(), &p.place);
    got.ack().await.unwrap();
}

pub async fn keeps_what_a_durable_acknowledged(f: &dyn Fixture) {
    let hub = f.connect("durable").await;
    hub.publish(event("evt.durable.x", 1)).await.unwrap();
    let second = hub.publish(event("evt.durable.x", 2)).await.unwrap();
    {
        let mut d = hub.consume("c", &["evt.durable.>".into()]).await.unwrap();
        next(&mut d).await.ack().await.unwrap();
    }
    let mut d = hub.consume("c", &["evt.durable.>".into()]).await.unwrap();
    let got = next(&mut d).await;
    assert_eq!(got.place(), &second.place);
    got.ack().await.unwrap();
    // Another name reads from the start.
    let mut other = hub
        .consume("other", &["evt.durable.>".into()])
        .await
        .unwrap();
    assert!(next(&mut other).await.place() < &second.place);
}

pub async fn delivers_a_note_to_its_seat(f: &dyn Fixture) {
    let sender = f.connect("noter").await;
    let seat = f.connect("seat-host").await;
    let p = sender
        .send_note("s1", Draft::new("note.assign", json!({ "task": 1 })))
        .await
        .unwrap();
    let mut d = seat.consume("s1", &["note.s1".into()]).await.unwrap();
    let got = next(&mut d).await;
    let m = got.message.as_ref().unwrap();
    assert_eq!(m.env.kind, "note.assign");
    assert_eq!(m.env.to.as_deref(), Some("s1"));
    assert_eq!(m.env.sender, "noter");
    assert_eq!(m.place, p.place);
    got.ack().await.unwrap();
    // A seat and a kind of `envelope.v1`'s form only.
    for (to, kind) in [
        ("", "note.assign"),
        ("*", "note.assign"),
        (">", "note.assign"),
        ("a b", "note.assign"),
        ("s.1", "note.assign"),
        ("s1", "note.a.b"),
        ("s1", "note."),
        ("s1", "evt.x.y"),
    ] {
        let r = sender.send_note(to, Draft::new(kind, json!({}))).await;
        assert!(matches!(r, Err(HubError::Invalid(_))), "{to:?} {kind:?}");
    }
    assert!(matches!(
        seat.requests("a.b").await,
        Err(HubError::Invalid(_))
    ));
}

pub async fn answers_a_request(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let unit = f.connect("answerer").await;
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let mut taken = unit.requests("answerer").await.unwrap();
    let ask = asker.request(Draft::new("req.answerer.add", json!({ "a": 2 })), until);
    let serve = async {
        let got = next(&mut taken).await;
        let m = got.message.as_ref().unwrap().clone();
        assert_eq!(m.env.until, Some(until));
        assert_eq!(m.env.sender, "asker");
        let sum = m.body["a"].as_u64().unwrap() + 1;
        // Only the unit answers, and its reply names the request.
        let stranger = f.connect("stranger").await;
        let named = json!({ "id": m.env.id, "state": "done" });
        assert!(matches!(
            stranger.answer(&m, named).await,
            Err(HubError::Denied { .. })
        ));
        let other = json!({ "id": "another", "state": "done" });
        assert!(matches!(
            unit.answer(&m, other).await,
            Err(HubError::Invalid(_))
        ));
        let body = json!({ "id": m.env.id, "state": "done", "value": sum });
        unit.answer(&m, body).await.unwrap();
        got.ack().await.unwrap();
        m.env.id
    };
    let (answer, id) = tokio::join!(ask, serve);
    let Answer::Reply(reply) = answer.unwrap() else {
        panic!("no reply")
    };
    assert_eq!(reply.env.kind, "reply.answerer.add");
    assert_eq!(reply.body, json!({ "id": id, "state": "done", "value": 3 }));
    assert_eq!(reply.env.sender, "answerer");
}

pub async fn a_request_with_no_answer_is_asked_again(f: &dyn Fixture) {
    let asker = f.connect("asker2").await;
    let unit = f.connect("late").await;
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let ask = asker.request(Draft::new("req.late.x", json!({})).id("late-ask"), until);
    let pass = async { f.clock().advance(chrono::Duration::seconds(31)) };
    let (answer, ()) = tokio::join!(ask, pass);
    assert_eq!(
        answer.unwrap(),
        Answer::NoAnswer {
            id: "late-ask".into()
        }
    );
    // The unit takes it after all, and a second ask under the id gets the reply.
    let mut taken = unit.requests("late").await.unwrap();
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let ask = asker.request(Draft::new("req.late.x", json!({})).id("late-ask"), until);
    let serve = async {
        // The first ask still waits to be taken, so the second is the same request.
        let got = next(&mut taken).await;
        let m = got.message.as_ref().unwrap().clone();
        assert_eq!(m.env.id, "late-ask");
        unit.answer(&m, json!({ "id": "late-ask", "state": "accepted" }))
            .await
            .unwrap();
        got.ack().await.unwrap();
    };
    let (answer, ()) = tokio::join!(ask, serve);
    assert!(matches!(answer.unwrap(), Answer::Reply(r) if r.body["state"] == "accepted"));
}

pub async fn fetches_a_message_by_id(f: &dyn Fixture) {
    let hub = f.connect("fetch").await;
    let p = hub.publish(event("evt.fetch.x", 7).id("f1")).await.unwrap();
    let got = hub.fetch("f1").await.unwrap().unwrap();
    assert_eq!(got.place, p.place);
    assert_eq!(got.body["n"], 7);
    assert_eq!(hub.fetch("none").await.unwrap(), None);
}

pub async fn keeps_documents_at_revisions(f: &dyn Fixture) {
    let hub = f.connect("docs").await;
    let name = "doc.docs.item.a";
    assert_eq!(hub.doc_get(name).await.unwrap(), None);
    let r1 = hub.doc_create(name, json!({ "n": 1 })).await.unwrap();
    assert!(matches!(
        hub.doc_create(name, json!({ "n": 9 })).await,
        Err(HubError::Conflict { expected: 0, .. })
    ));
    let r2 = hub.doc_update(name, json!({ "n": 2 }), r1).await.unwrap();
    assert!(r2 > r1);
    assert!(matches!(
        hub.doc_update(name, json!({ "n": 3 }), r1).await,
        Err(HubError::Conflict { expected, .. }) if expected == r1.0
    ));
    let now = hub.doc_get(name).await.unwrap().unwrap();
    assert_eq!((now.value, now.revision), (json!({ "n": 2 }), r2));
    let then = hub.doc_get_at(name, r1).await.unwrap().unwrap();
    assert_eq!(then.value, json!({ "n": 1 }));
    hub.doc_create("doc.docs.item.b", json!(1)).await.unwrap();
    hub.doc_create("doc.docs.other", json!(1)).await.unwrap();
    assert_eq!(
        hub.doc_keys("doc.docs.item.").await.unwrap(),
        ["doc.docs.item.a", "doc.docs.item.b"]
    );
    assert_eq!(
        hub.doc_get_at(name, Revision(r2.0 + 99)).await.unwrap(),
        None
    );
}

pub async fn watches_a_document(f: &dyn Fixture) {
    let hub = f.connect("watch").await;
    let name = "doc.watch.v";
    let mut fresh = hub.doc_watch("doc.watch.w").await.unwrap();
    let r1 = hub.doc_create(name, json!(1)).await.unwrap();
    let mut w = hub.doc_watch(name).await.unwrap();
    assert_eq!(w.next().await.unwrap().unwrap().revision, r1);
    let r2 = hub.doc_update(name, json!(2), r1).await.unwrap();
    let got = w.next().await.unwrap().unwrap();
    assert_eq!((got.value, got.revision), (json!(2), r2));
    let rw = hub.doc_create("doc.watch.w", json!("w")).await.unwrap();
    assert_eq!(fresh.next().await.unwrap().unwrap().revision, rw);
}

pub async fn refuses_what_the_names_do_not_grant(f: &dyn Fixture) {
    let hub = f.connect("rights").await;
    assert!(matches!(
        hub.publish(event("evt.other.x", 1)).await,
        Err(HubError::Denied { .. })
    ));
    assert!(matches!(
        hub.doc_create("doc.other.k", json!(1)).await,
        Err(HubError::Denied { .. })
    ));
    assert!(matches!(
        hub.publish(event("evt.rights", 1)).await,
        Err(HubError::Invalid(_))
    ));
    // A note, and a request that no row names: no one sends them.
    assert!(matches!(
        hub.send_note("s1", Draft::new("note.assign", json!({})))
            .await,
        Err(HubError::Denied { .. })
    ));
    let until = f.clock().now();
    assert!(matches!(
        hub.request(Draft::new("req.other.x", json!({})), until)
            .await,
        Err(HubError::Denied { .. })
    ));
    // Another unit's requests are not this one's to take.
    assert!(matches!(
        hub.requests("other").await,
        Err(HubError::Denied { .. })
    ));
    // A unit on every host has an identity for each, with the unit's rights.
    let host = f.connect("per-host.host-a").await;
    host.publish(event("evt.per-host.x", 1)).await.unwrap();
    host.publish(event("evt.roles.x", 1)).await.unwrap();
    host.doc_create("doc.per-host.a/b=c", json!(1))
        .await
        .unwrap();
    drop(host.requests("per-host").await.unwrap());
    for bad in ["evt..x", "evt.a b", "evt.>.x"] {
        assert!(
            matches!(
                host.consume("bad", &[bad.into()]).await,
                Err(HubError::Invalid(_))
            ),
            "{bad}"
        );
    }
}

/// What a reader cannot read, an envelope that `envelope.v1` refuses, is not sent: a
/// request so refused does not wait for an answer that no taker gives.
pub async fn refuses_what_no_reader_reads(f: &dyn Fixture) {
    let unreadable = |r: Result<SendReceipt, HubError>| matches!(r, Err(HubError::Invalid(_)));
    let hub = f.connect("unread").await;
    assert!(unreadable(hub.publish(event("evt.unread.x", 1).v(0)).await));
    // Also under an id that the hub has stored: refused, not a duplicate.
    hub.publish(event("evt.unread.x", 1).id("u1"))
        .await
        .unwrap();
    let again = hub.publish(event("evt.unread.x", 1).id("u1").v(0)).await;
    assert!(unreadable(again));
    assert!(unreadable(hub.publish(event("evt.unread.X", 1)).await));
    let noter = f.connect("noter").await;
    let note = Draft::new("note.assign", json!({})).v(0);
    assert!(unreadable(noter.send_note("s2", note).await));
    let asker = f.connect("asker").await;
    let count = Draft::new("req.answerer.add", json!({ "a": 1 })).v(0);
    let asked = asker.request(count, f.clock().now()).await;
    assert!(matches!(asked, Err(HubError::Invalid(_))), "{asked:?}");
    let mut d = hub.consume("c", &["evt.unread.>".into()]).await.unwrap();
    let readable = hub.publish(event("evt.unread.x", 2)).await.unwrap();
    // What is stored is the readable ones only, in order.
    let first = next(&mut d).await;
    assert_eq!(first.message.as_ref().unwrap().env.id, "u1");
    first.ack().await.unwrap();
    let second = next(&mut d).await;
    assert_eq!(second.place(), &readable.place);
    second.ack().await.unwrap();
}

/// A request's deadline is the whole second that its envelope carries, at or after the
/// one asked: the sender waits to it, and the unit that takes it before then reads it
/// in time. At .250 a request due at .750 is due at the next second at both ends.
pub async fn keeps_a_deadline_in_whole_seconds(f: &dyn Fixture) {
    use chrono::SubsecRound;
    let clock = f.clock();
    let asker = f.connect("asker3").await;
    let unit = f.connect("due").await;
    let whole = clock.now().trunc_subsecs(0) + chrono::Duration::seconds(1);
    clock.set(whole + chrono::Duration::milliseconds(250));
    let due = clock.now() + chrono::Duration::milliseconds(500);
    let mut taken = unit.requests("due").await.unwrap();
    let ask = asker.request(Draft::new("req.due.x", json!({})).id("due-ask"), due);
    tokio::pin!(ask);
    // The ask goes on as the unit takes it: a hub may send it only once polled again.
    let got = tokio::select! {
        r = &mut ask => panic!("the ask ended before it was taken: {r:?}"),
        got = next(&mut taken) => got,
    };
    let until = got.message.as_ref().unwrap().env.until.unwrap();
    let second = whole + chrono::Duration::seconds(1);
    assert_eq!(until, second);
    assert!(clock.now() < until, "in time as it is read");
    // Past the fraction asked, short of the second: the sender still waits.
    clock.set(second - chrono::Duration::milliseconds(1));
    assert!(futures::poll!(&mut ask).is_pending());
    clock.set(second);
    assert_eq!(
        ask.await.unwrap(),
        Answer::NoAnswer {
            id: "due-ask".into()
        }
    );
    got.ack().await.unwrap();
}
