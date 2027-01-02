use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::super::{Ctx, Handled, Running, Service, Unit};
use crate::clock::Clock as _;
use crate::hub::memory::MemoryHub;
use crate::hub::{Answer, Draft, Hub, Message};
use crate::journal::{self, Cause, Effect, Lane};
use crate::way::{Level, Reply, State};

mod edge;
mod order;
mod review;

async fn ask(hub: &MemoryHub, to: &str, body: Value) -> Reply {
    let op = hub.connect("operator");
    let until = op.clock().now() + chrono::Duration::minutes(1);
    let Answer::Reply(reply) = op.request(Draft::new(to, body), until).await.unwrap() else {
        panic!("no reply to {to}");
    };
    Reply::of(&reply.body).unwrap().1
}

async fn health_check(hub: &MemoryHub, name: &str) -> Option<Value> {
    let reply = ask(hub, "req.worker.health", json!({})).await;
    assert_eq!(reply.state, State::Done);
    let checks = reply.value.unwrap()["checks"].as_array().unwrap().clone();
    checks.into_iter().find(|c| c["name"] == name)
}

#[derive(Clone, Default)]
struct Keyed {
    jammed: Arc<AtomicBool>,
    shared_jammed: Arc<AtomicBool>,
    ran: Arc<Mutex<Vec<String>>>,
    gate_doc: Option<String>,
}

#[async_trait]
impl Unit for Keyed {
    async fn lane(&self, _: &Ctx, m: &Message) -> crate::hub::Result<Option<String>> {
        Ok(m.body["lane"].as_str().map(str::to_owned))
    }

    async fn handle(&self, _: &Ctx, m: &Message) -> Handled {
        if self.shared_jammed.load(Ordering::SeqCst) {
            return Handled::Stuck("shared blocked".into());
        }
        self.ran.lock().unwrap().push(m.env.id.clone());
        Handled::Done
    }

    async fn step(&self, ctx: &Ctx, lane: &Lane, cause: &Cause) -> Handled {
        match cause {
            Cause::Message(m) => {
                if let Some(doc) = &self.gate_doc {
                    let _ = ctx.hub.doc_get(&format!("{doc}.{}", m.env.id)).await;
                }
                if m.body["jam"] == true && self.jammed.load(Ordering::SeqCst) {
                    return Handled::Stuck("jammed".into());
                }
                let mut seen: Vec<String> = lane.state().unwrap();
                seen.push(m.env.id.clone());
                lane.commit(&seen, vec![]).await.unwrap();
                self.ran.lock().unwrap().push(m.env.id.clone());
                Handled::Done
            }
            Cause::Wake { tag } => {
                self.ran
                    .lock()
                    .unwrap()
                    .push(format!("wake:{}:{tag}", lane.key()));
                Handled::Done
            }
            _ => Handled::Done,
        }
    }
}

async fn start(hub: &MemoryHub, unit: Keyed) -> Running {
    let worker = Arc::new(hub.connect("worker"));
    let now = worker.clock().now();
    Service::new("worker", "v1", worker)
        .boot(now, None)
        .consume(&["evt.worker.task", "evt.worker.shared"])
        .start(unit)
        .await
        .unwrap()
}

async fn start_jammed() -> (MemoryHub, Keyed, Running) {
    let (hub, _) = MemoryHub::scripted();
    hub.only("req.worker.override", &["operator"]);
    let unit = Keyed::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let running = start(&hub, unit.clone()).await;
    (hub, unit, running)
}

async fn send(hub: &MemoryHub, kind: &str, id: &str, body: Value) -> crate::Place {
    hub.connect("worker")
        .publish(Draft::new(kind, body).id(id))
        .await
        .unwrap()
        .place
}

#[tokio::test]
async fn a_held_lane_stops_only_itself_while_another_goes_on() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.health", &["operator"]);
    let unit = Keyed::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let mut running = start(&hub, unit.clone()).await;

    let a1 = send(
        &hub,
        "evt.worker.task",
        "a1",
        json!({"lane": "a", "jam": true}),
    )
    .await;
    let b1 = send(&hub, "evt.worker.task", "b1", json!({"lane": "b"})).await;
    let a2 = send(&hub, "evt.worker.task", "a2", json!({"lane": "a"})).await;
    let b2 = send(&hub, "evt.worker.task", "b2", json!({"lane": "b"})).await;

    let status = running
        .wait(|s| s.held_lanes.contains_key("a") && s.handled.len() == 2)
        .await;
    assert_eq!(
        status.held_lanes.get("a").map(String::as_str),
        Some("jammed")
    );
    assert_eq!(*unit.ran.lock().unwrap(), ["b1", "b2"]);
    let client = hub.connect("worker");
    for place in [&a1, &b1, &a2, &b2] {
        assert!(client.settled("worker", "worker", place).await.unwrap());
    }
    let check = health_check(&hub, "lanes").await.unwrap();
    assert_eq!(check["level"], serde_json::to_value(Level::Fail).unwrap());
    assert!(check["detail"].as_str().unwrap().contains("a: jammed"));

    unit.jammed.store(false, Ordering::SeqCst);
    clock.advance(chrono::Duration::seconds(30));
    let status = running
        .wait(|s| s.held_lanes.is_empty() && s.handled.len() == 4)
        .await;
    assert_eq!(*unit.ran.lock().unwrap(), ["b1", "b2", "a1", "a2"]);
    assert!(status.held_lanes.is_empty());
    let check = health_check(&hub, "lanes").await.unwrap();
    assert_eq!(check["level"], serde_json::to_value(Level::Ok).unwrap());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_start_from_lane_documents_resumes_order_unsent_effects_and_holds() {
    let (hub, clock) = MemoryHub::scripted();
    let worker: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
    let p1 = send(&hub, "evt.worker.task", "a1", json!({"lane": "a"})).await;
    let p2 = send(&hub, "evt.worker.task", "c1", json!({"lane": "c"})).await;
    let p3 = send(&hub, "evt.worker.task", "b1", json!({"lane": "b"})).await;
    let p4 = send(&hub, "evt.worker.task", "a2", json!({"lane": "a"})).await;
    let read = async |p: &crate::Place| worker.read_at(p).await.unwrap().unwrap();

    let la = Lane::open(worker.clone(), "worker", "a").await.unwrap();
    la.take(&read(&p1).await).await.unwrap();
    la.take(&read(&p4).await).await.unwrap();
    la.hold("broken").await.unwrap();

    let lb = Lane::open(worker.clone(), "worker", "b").await.unwrap();
    lb.take(&read(&p3).await).await.unwrap();
    hub.cut("evt.worker.recovered", 0);
    let out = vec![Effect::Publish(Draft::new(
        "evt.worker.recovered",
        json!(1),
    ))];
    assert!(lb.commit(&Vec::<String>::new(), out).await.is_err());

    let lc = Lane::open(worker.clone(), "worker", "c").await.unwrap();
    lc.take(&read(&p2).await).await.unwrap();

    let ld = Lane::open(worker.clone(), "worker", "d").await.unwrap();
    ld.commit(&0u64, vec![]).await.unwrap();
    ld.close().await.unwrap();
    drop((la, lb, lc, ld));

    let unit = Keyed::default();
    let mut running = Service::new("worker", "v1", worker.clone())
        .boot(clock.now(), None)
        .start(unit.clone())
        .await
        .unwrap();

    let status = running
        .wait(|s| s.held_lanes.contains_key("a") && s.handled.len() == 2)
        .await;
    assert_eq!(*unit.ran.lock().unwrap(), ["c1", "b1"]);
    assert_eq!(
        status.held_lanes.get("a").map(String::as_str),
        Some("broken")
    );
    let recovered = hub
        .stored()
        .into_iter()
        .filter(|m| m.subject == "evt.worker.recovered")
        .count();
    assert_eq!(recovered, 1);
    assert!(
        !journal::lanes(&*worker, "worker")
            .await
            .unwrap()
            .contains(&"d".into())
    );

    clock.advance(chrono::Duration::seconds(30));
    running
        .wait(|s| s.held_lanes.is_empty() && s.handled.len() == 4)
        .await;
    assert_eq!(*unit.ran.lock().unwrap(), ["c1", "b1", "a1", "a2"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn shared_lane_hold_blocks_keyed_lanes_until_resolved() {
    let (hub, clock) = MemoryHub::scripted();
    let worker: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
    let unit = Keyed::default();
    unit.shared_jammed.store(true, Ordering::SeqCst);

    let la = Lane::open(worker.clone(), "worker", "a").await.unwrap();
    let wake_at = clock.now() + chrono::Duration::seconds(5);
    let wake = Effect::Wake {
        tag: "t".into(),
        at: wake_at,
    };
    la.commit(&Vec::<String>::new(), vec![wake]).await.unwrap();
    drop(la);

    let mut running = start(&hub, unit.clone()).await;
    send(&hub, "evt.worker.shared", "s1", json!({})).await;
    running.wait(|s| s.stuck.is_some()).await;

    clock.set(wake_at);
    hub.until(|h| {
        h.writes().iter().any(|w| {
            w.name == "doc.worker.lane.a" && !w.value["entries"].as_array().unwrap().is_empty()
        })
    })
    .await;
    assert!(unit.ran.lock().unwrap().is_empty());

    unit.shared_jammed.store(false, Ordering::SeqCst);
    clock.advance(chrono::Duration::seconds(30));
    running.wait(|s| s.stuck.is_none()).await;
    hub.until(|_| unit.ran.lock().unwrap().len() == 2).await;
    assert_eq!(*unit.ran.lock().unwrap(), ["s1", "wake:a:t"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn skip_and_unskip_act_on_a_held_lane_entry() {
    let (hub, unit, mut running) = start_jammed().await;
    send(
        &hub,
        "evt.worker.task",
        "a1",
        json!({"lane": "a", "jam": true}),
    )
    .await;
    send(&hub, "evt.worker.task", "a2", json!({"lane": "a"})).await;
    running.wait(|s| s.held_lanes.contains_key("a")).await;

    let skip = json!({ "way": "skip", "item": { "id": "a1" }, "reason": "jammed" });
    assert_eq!(ask(&hub, "req.worker.override", skip).await, Reply::done());
    running
        .wait(|s| s.held_lanes.is_empty() && s.handled.len() == 2)
        .await;
    assert_eq!(*unit.ran.lock().unwrap(), ["a2"]);

    let unskip = json!({ "way": "unskip", "item": { "id": "a1" }, "reason": "mended" });
    assert_eq!(
        ask(&hub, "req.worker.override", unskip.clone()).await.state,
        State::Refused
    );

    unit.jammed.store(false, Ordering::SeqCst);
    assert_eq!(
        ask(&hub, "req.worker.override", unskip).await,
        Reply::done()
    );
    assert_eq!(*unit.ran.lock().unwrap(), ["a2", "a1"]);
    let worker: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
    let la = Lane::open(worker, "worker", "a").await.unwrap();
    assert_eq!(la.state::<Vec<String>>().unwrap(), ["a2", "a1"]);
    running.stop().await.unwrap();
}
