//! The hub and the process stop at every write, and each effect is found once.

use futures::StreamExt as _;
use serde_json::json;

use super::*;
use crate::Reply;
use crate::hub::memory::MemoryClient;

/// The causes of both lanes: each publishes one `evt.worker.got`.
const ALL: [&str; 6] = ["answer", "changed", "go", "handed a", "handed b", "wake"];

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
                until: now + chrono::Duration::hours(23),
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

/// One process of the unit, until the message `go` is settled and no lane is left.
async fn life(client: &MemoryClient, go: &Place) -> Result<()> {
    let hub: Arc<dyn Hub> = Arc::new(client.clone());
    let mut given = hub.consume("worker", &["evt.feed.go".into()]).await?;
    let mut left = 0;
    loop {
        for key in lanes(&*hub, "worker").await? {
            work(&hub, Lane::open(hub.clone(), "worker", &key).await?).await?;
        }
        if hub.settled("worker", "worker", go).await? {
            // One that was made by the last pass has the next.
            match lanes(&*hub, "worker").await?.as_slice() {
                [] => return Ok(()),
                keys => assert!(left < 2, "{keys:?} are left"),
            }
            left += 1;
            continue;
        }
        let d = given.next().await.expect("a delivery")?;
        let lane = Lane::open(hub.clone(), "worker", "a").await?;
        lane.take(d.message.as_ref().unwrap()).await?;
        d.ack().await?;
        work(&hub, lane).await?;
    }
}

struct World {
    hub: MemoryHub,
    worker: MemoryClient,
    go: Place,
    /// Answers each request and leaves it unacknowledged: for as long the hub here joins
    /// one asked again to it, as NATS does for its duplicate window.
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
    let go = hub.connect("feed").publish(go).await.unwrap().place;
    World {
        go,
        worker: hub.connect("worker"),
        hub,
        other: tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Some(d) = asked.next().await {
                let d = d.unwrap();
                let m = d.message.as_ref().unwrap();
                let body = Reply::done().body(&m.env.id);
                other.answer(m, body).await.unwrap();
                kept.push(d);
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
        assert_eq!(of("req.other.work").len(), 1, "{case}");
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
            let cut = match life(&w.worker, &w.go).await {
                Ok(()) => false,
                Err(HubError::Unreachable { reason, .. }) => {
                    assert_eq!(reason, format!("cut at {name}"));
                    life(&w.worker, &w.go).await.expect(&case);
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
                done = life(&w.worker, &w.go) => {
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
