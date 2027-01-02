use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::FutureExt as _;
use futures::StreamExt as _;
use serde_json::{Value, json};

use super::{Keyed, health_check, send, start};
use crate::clock::Clock as _;
use crate::hub::memory::{Ev, MemoryHub};
use crate::hub::{Answer, Draft, Hub, Message};
use crate::journal::{self, Cause, Effect, Lane};
use crate::service::{Ctx, Handled, Service, Unit};
use crate::way::{Level, Reply};

#[tokio::test]
async fn evt_order_concurrency_and_clean_stop() {
    // 1. Default lanes_at_once = 1: EVT/2 and EVT/3 ack while EVT/1 runs, then run in order.
    let (hub, _) = MemoryHub::scripted();
    let unit = Keyed {
        gate_doc: Some("doc.worker.gate".into()),
        ..Keyed::default()
    };
    let g1 = hub.gate("get:doc.worker.gate.e1");
    let mut running = start(&hub, unit.clone()).await;
    send(&hub, "evt.worker.task", "e1", json!({"lane": "a"})).await;
    g1.reached().await;
    let p2 = send(&hub, "evt.worker.task", "e2", json!({"lane": "b"})).await;
    let p3 = send(&hub, "evt.worker.task", "e3", json!({"lane": "a"})).await;
    hub.until(|h| h.events(&p2) == [Ev::Ack] && h.events(&p3) == [Ev::Ack])
        .await;
    assert!(unit.ran.lock().unwrap().is_empty());
    g1.open();
    running.wait(|s| s.handled.len() == 3).await;
    assert_eq!(*unit.ran.lock().unwrap(), ["e1", "e2", "e3"]);
    running.stop().await.unwrap();

    // 2. [kit] lanes_at_once = 2 from host file, and clean stop finishes running steps only.
    let (hub, clock) = MemoryHub::scripted();
    let dir = crate::testing::hub_process::OwnedDir::new("kit-lanes").unwrap();
    let file = dir.path().join("host.toml");
    std::fs::write(&file, "[kit]\nlanes_at_once = 2\n").unwrap();
    let unit = Keyed {
        gate_doc: Some("doc.worker.gate".into()),
        ..Keyed::default()
    };
    let ga1 = hub.gate("get:doc.worker.gate.a1");
    let gb1 = hub.gate("get:doc.worker.gate.b1");
    let running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
        .boot(clock.now(), None)
        .host_file(&file)
        .consume(&["evt.worker.task"])
        .start(unit.clone())
        .await
        .unwrap();
    send(&hub, "evt.worker.task", "a1", json!({"lane": "a"})).await;
    send(&hub, "evt.worker.task", "a2", json!({"lane": "a"})).await;
    send(&hub, "evt.worker.task", "b1", json!({"lane": "b"})).await;
    ga1.reached().await;
    gb1.reached().await;
    let mut stop = Box::pin(running.stop());
    assert!(stop.as_mut().now_or_never().is_none());
    ga1.open();
    gb1.open();
    stop.await.unwrap();
    let mut ran = unit.ran.lock().unwrap().clone();
    ran.sort();
    assert_eq!(ran, ["a1", "b1"]);
}

#[derive(Clone, Default)]
struct Reactive {
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Unit for Reactive {
    async fn lane(&self, _: &Ctx, m: &Message) -> crate::hub::Result<Option<String>> {
        Ok(m.body["lane"].as_str().map(str::to_owned))
    }

    async fn step(&self, ctx: &Ctx, lane: &Lane, cause: &Cause) -> Handled {
        let mut did: Vec<String> = lane.state().unwrap();
        let tag = match cause {
            Cause::Message(_) => "msg".into(),
            Cause::Wake { tag } => format!("wake:{tag}"),
            Cause::Answer {
                answer: Answer::Reply(m),
                ..
            } => format!("ans:{}", m.body["value"]),
            Cause::Changed { tag, doc } => format!("doc:{tag}:{}", doc.value),
            Cause::Handed { from, tag, .. } => format!("hand:{from}:{tag}"),
            other => format!("{other:?}"),
        };
        if !did.contains(&tag) {
            did.push(tag.clone());
            let mut out = Vec::new();
            if tag == "msg" && lane.key() == "a" {
                let now = ctx.hub.clock().now();
                out.push(Effect::Wake {
                    tag: "w".into(),
                    at: now + chrono::Duration::seconds(5),
                });
                out.push(Effect::Ask {
                    request: Draft::new("req.other.work", Value::Null),
                    until: now + chrono::Duration::minutes(5),
                });
                out.push(Effect::Watch {
                    tag: "c".into(),
                    doc: "doc.other.seen".into(),
                });
                out.push(Effect::Hand {
                    lane: "b".into(),
                    tag: "go".into(),
                    body: json!(1),
                });
            }
            lane.commit(&did, out).await.unwrap();
        }
        self.seen
            .lock()
            .unwrap()
            .push(format!("{}:{tag}", lane.key()));
        if lane.key() == "b" || did.len() == 4 {
            lane.close().await.unwrap();
        }
        Handled::Done
    }
}

#[tokio::test]
async fn waits_hands_close_and_lane_warn() {
    let (hub, clock) = MemoryHub::scripted();
    hub.keep_receipts();
    hub.only("req.other.work", &["worker"]);
    hub.only("req.worker.health", &["operator"]);
    let other = hub.connect("other");
    let mut asked = other.requests("other").await.unwrap();
    let dir = crate::testing::hub_process::OwnedDir::new("kit-lane-warn").unwrap();
    let file = dir.path().join("host.toml");
    std::fs::write(&file, "[kit]\nlane_warn = 1\n").unwrap();

    let unit = Reactive::default();
    let running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
        .boot(clock.now(), None)
        .host_file(&file)
        .consume(&["evt.worker.task"])
        .start(unit.clone())
        .await
        .unwrap();

    send(&hub, "evt.worker.task", "m1", json!({"lane": "a"})).await;
    let req = asked.next().await.unwrap().unwrap();
    let rm = req.message.as_ref().unwrap();
    other
        .answer(rm, Reply::value(json!("ok")).body(&rm.env.id))
        .await
        .unwrap();
    req.ack().await.unwrap();
    other.doc_create("doc.other.seen", json!(7)).await.unwrap();
    clock.advance(chrono::Duration::seconds(5));
    hub.until(|_| unit.seen.lock().unwrap().len() == 5).await;

    let mut seen = unit.seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        [
            "a:ans:\"ok\"",
            "a:doc:c:7",
            "a:msg",
            "a:wake:w",
            "b:hand:a:go"
        ]
    );
    let worker = hub.connect("worker");
    for name in ["doc.worker.lane.a", "doc.worker.lane.b"] {
        let mut watch = worker.doc_watch(name).await.unwrap();
        if worker.doc_get(name).await.unwrap().is_some() {
            while !watch.next().await.unwrap().unwrap().is_deleted() {}
        }
    }
    assert!(journal::lanes(&worker, "worker").await.unwrap().is_empty());

    send(&hub, "evt.worker.task", "k1", json!({"lane": "x"})).await;
    send(&hub, "evt.worker.task", "k2", json!({"lane": "y"})).await;
    hub.until(|_| unit.seen.lock().unwrap().len() == 7).await;
    let check = health_check(&hub, "lanes").await.unwrap();
    assert_eq!(check["level"], serde_json::to_value(Level::Warn).unwrap());
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("above [kit] lane_warn")
    );
    running.stop().await.unwrap();
}
