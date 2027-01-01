use std::collections::BTreeSet;

use futures::{FutureExt as _, StreamExt as _};
use serde_json::json;

use super::*;
use crate::clock::ScriptedClock;
use crate::hub::memory::{MemoryClient, MemoryHub};
use crate::{Answer, Clock, Draft, Reply, Seat};

/// The causes of both lanes: each publishes one `evt.worker.got`.
const ALL: [&str; 6] = ["answer", "changed", "go", "handed a", "handed b", "wake"];

const NOTE: &str = "note.control.desk";

fn desk() -> Seat {
    Seat::from_key("control.desk").unwrap()
}

fn tagged(cause: &Cause, lane: &Lane) -> String {
    match cause {
        Cause::Message(m) => {
            assert_eq!(m.body, json!("go"));
            "go".into()
        }
        Cause::Answer { ask, answer } => {
            let Answer::Reply(m) = answer else {
                panic!("{answer:?}")
            };
            assert_eq!(m.body, Reply::done().body(ask));
            "answer".into()
        }
        Cause::Wake { tag } => tag.clone(),
        Cause::Changed { tag, doc } => {
            assert_eq!(doc.value, json!("seen"));
            tag.clone()
        }
        Cause::Handed { from, tag, body } => {
            assert_eq!((from.as_str(), body), ("a", &json!([tag])));
            format!("handed {}", lane.key())
        }
    }
}

/// A step that may be given again: by its state it does each thing in one commit.
async fn step(lane: &Lane, cause: &Cause, now: crate::Time) -> Result<()> {
    let mut did: Vec<String> = lane.state()?;
    let tag = tagged(cause, lane);
    let got = Effect::Publish(Draft::new("evt.worker.got", json!(tag)));
    if !did.contains(&tag) {
        did.push(tag.clone());
        let sent = lane.commit(&did, vec![got]).await?;
        assert!(sent[0].place.is_some());
    }
    if tag == "go" && !did.contains(&"made".to_owned()) {
        did.push("made".into());
        let hand = |lane: &str| Effect::Hand {
            lane: lane.into(),
            tag: "hand".into(),
            body: json!(["hand"]),
        };
        let out = vec![
            Effect::Publish(Draft::new("evt.worker.made", json!(1))),
            Effect::Note {
                to: desk(),
                note: Draft::new("note.made", json!(2)),
            },
            Effect::Ask {
                request: Draft::new("req.other.work", json!(3)),
                until: now + chrono::Duration::days(1),
            },
            Effect::Wake {
                tag: "wake".into(),
                at: now,
            },
            Effect::Watch {
                tag: "changed".into(),
                doc: "doc.other.seen".into(),
            },
            hand("a"),
            hand("b"),
        ];
        assert_eq!(lane.commit(&did, out).await?.len(), 7);
    }
    // `a` has all but the hand of `b`, and `made`.
    if lane.key() == "b" || did.len() == ALL.len() {
        lane.close().await?;
    }
    Ok(())
}

/// The owner of the lane, until its work is over.
async fn work(hub: &Arc<dyn Hub>, lane: Lane) -> Result<()> {
    loop {
        while let Some(cause) = lane.cause().await? {
            step(&lane, &cause, hub.clock().now()).await?;
            lane.done().await?;
        }
        if lane.closed() {
            return Ok(());
        }
        lane.wait().await?;
    }
}

/// One process of the unit, until nothing is left to do.
async fn life(client: &MemoryClient) -> Result<()> {
    let hub: Arc<dyn Hub> = Arc::new(client.clone());
    let mut given = hub.consume("worker", &["evt.feed.go".into()]).await?;
    loop {
        for key in lanes(&*hub, "worker").await? {
            work(&hub, Lane::open(hub.clone(), "worker", &key).await?).await?;
        }
        let Some(Some(d)) = given.next().now_or_never() else {
            if lanes(&*hub, "worker").await?.is_empty() {
                return Ok(());
            }
            continue;
        };
        let (d, lane) = (d?, Lane::open(hub.clone(), "worker", "a").await?);
        lane.take(d.message.as_ref().unwrap()).await?;
        d.ack().await?;
        work(&hub, lane).await?;
    }
}

struct World {
    hub: MemoryHub,
    worker: MemoryClient,
    /// Answers each request, also one that is asked again.
    other: tokio::task::JoinHandle<()>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.other.abort();
    }
}

async fn world() -> World {
    let (hub, _) = MemoryHub::scripted();
    hub.grant("worker", "note.>");
    hub.only("req.other.work", &["worker"]);
    let other = hub.connect("other");
    other
        .doc_create("doc.other.seen", json!("seen"))
        .await
        .unwrap();
    let mut asked = other.requests("other").await.unwrap();
    let go = Draft::new("evt.feed.go", json!("go"));
    hub.connect("feed").publish(go).await.unwrap();
    World {
        worker: hub.connect("worker"),
        hub,
        other: tokio::spawn(async move {
            while let Some(d) = asked.next().await {
                let d = d.unwrap();
                let m = d.message.as_ref().unwrap();
                let body = Reply::done().body(&m.env.id);
                other.answer(m, body).await.unwrap();
                d.ack().await.unwrap();
            }
        }),
    }
}

impl World {
    fn found_once(&self, case: &str) {
        let stored = self.hub.stored();
        let of = |subject: &str| -> Vec<Message> {
            let of = stored.iter().filter(|m| m.subject == subject);
            of.map(|m| m.decode().unwrap()).collect()
        };
        let mut got: Vec<_> = of("evt.worker.got").into_iter().map(|m| m.body).collect();
        got.sort_by_key(Value::to_string);
        assert_eq!(got, ALL.map(|tag| json!(tag)), "{case}");
        assert_eq!(of("evt.worker.made").len(), 1, "{case}");
        assert_eq!(of(NOTE).len(), 1, "{case}");
        // Asked again, it is the one request.
        let asked: BTreeSet<_> = of("req.other.work").into_iter().map(|m| m.env.id).collect();
        assert_eq!(asked.len(), 1, "{case}");
    }
}

/// Each write and each send, cut before it is made: after every one before it.
#[tokio::test]
async fn a_cut_after_every_write_leaves_each_effect_once() {
    let mut cuts = 0;
    for name in [
        "doc.worker.lane.a",
        "doc.worker.lane.b",
        "evt.worker.got",
        "evt.worker.made",
        NOTE,
        "req.other.work",
        "ack:EVT/1",
    ] {
        for after in 0.. {
            let w = world().await;
            w.hub.cut(name, after);
            let case = format!("{name} after {after}");
            let cut = match life(&w.worker).await {
                Ok(()) => false,
                Err(HubError::Unreachable { reason, .. }) => {
                    assert_eq!(reason, format!("cut at {name}"));
                    life(&w.worker).await.expect(&case);
                    true
                }
                Err(e) => panic!("{case}: {e}"),
            };
            w.found_once(&case);
            if !cut {
                assert!(after > 0, "{name} is written");
                break;
            }
            cuts += 1;
        }
    }
    assert!(cuts > 25, "{cuts}");
}

/// Each write made, and its process gone before it knows: every update of each lane.
#[tokio::test]
async fn a_process_that_ends_after_every_write_leaves_each_effect_once() {
    for (key, least) in [("a", 15), ("b", 3)] {
        let w = world().await;
        let mut lives = 0;
        loop {
            let wrote = w.hub.gate(&format!("wrote:doc.worker.lane.{key}"));
            tokio::select! {
                biased;
                () = wrote.reached() => lives += 1,
                done = life(&w.worker) => {
                    done.unwrap();
                    break;
                }
            }
            assert!(lives < 100, "{key}: a life after a write goes on from it");
        }
        w.found_once(key);
        assert!(lives >= least, "{key}: {lives}");
    }
}

async fn lane(hub: &MemoryHub, key: &str) -> Lane {
    let worker = Arc::new(hub.connect("worker"));
    Lane::open(worker, "worker", key).await.unwrap()
}

fn event(n: u64) -> Effect {
    Effect::Publish(Draft::new("evt.worker.made", json!(n)))
}

fn past_the_window(clock: &ScriptedClock) {
    clock.advance(chrono::Duration::days(2));
}

#[tokio::test]
async fn past_the_duplicate_window_a_send_is_looked_for_by_its_id() {
    let (hub, clock) = MemoryHub::scripted();
    let made = || {
        let stored = hub.stored();
        stored
            .iter()
            .filter(|m| m.subject == "evt.worker.made")
            .count()
    };
    // Sent, and no later write says so.
    lane(&hub, "a")
        .await
        .commit(&1, vec![event(1)])
        .await
        .unwrap();
    past_the_window(&clock);
    lane(&hub, "a").await;
    assert_eq!(made(), 1);
    // Not sent.
    hub.cut("evt.worker.made", 0);
    let b = lane(&hub, "b").await;
    assert!(b.commit(&2, vec![event(2)]).await.is_err());
    assert_eq!(made(), 1);
    past_the_window(&clock);
    let b = lane(&hub, "b").await;
    assert_eq!((made(), b.state::<u64>().unwrap()), (2, 2));
}

#[tokio::test]
async fn an_owner_whose_lane_moved_on_writes_and_sends_nothing() {
    let (hub, _) = MemoryHub::scripted();
    let old = lane(&hub, "a").await;
    old.commit(&1, vec![]).await.unwrap();
    let new = lane(&hub, "a").await;
    // What another lane hands over moves nobody on.
    let hand = Effect::Hand {
        lane: "a".into(),
        tag: "t".into(),
        body: Value::Null,
    };
    lane(&hub, "b").await.commit(&0, vec![hand]).await.unwrap();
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
    let hand = |tag: &str| Effect::Hand {
        lane: "a".into(),
        tag: tag.into(),
        body: Value::Null,
    };
    let a = lane(&hub, "a").await;
    let both = vec![hand("first"), hand("second")];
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
    let (hub, _) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    let draft = |kind: &str| Draft::new(kind, Value::Null);
    let hand = |lane: &str| Effect::Hand {
        lane: lane.into(),
        tag: "t".into(),
        body: Value::Null,
    };
    let watch = Effect::Watch {
        tag: "t".into(),
        doc: "evt.other.x".into(),
    };
    for bad in [
        Effect::Publish(draft("note.x")),
        Effect::Publish(draft("evt.worker.made").id("not an id")),
        Effect::Publish(draft("evt.worker.made").expected_events_tail(0)),
        hand("not a key"),
        watch,
    ] {
        let refused = a.commit(&1, vec![bad.clone()]).await;
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{bad:?}");
    }
    assert!(hub.writes().is_empty());
}
