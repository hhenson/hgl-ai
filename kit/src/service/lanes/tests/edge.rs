use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::{Keyed, ask, health_check, send};
use crate::clock::{Clock as _, ScriptedClock};
use crate::hub::memory::{Ev, MemoryHub};
use crate::hub::{Answer, Draft, Hub, Message};
use crate::journal::{Cause, Effect, Lane};
use crate::service::{Ctx, Handled, Service, Unit, ready, scm};
use crate::way::{Level, Reply, State};

#[derive(Clone)]
struct ReviewUnit {
    hub: MemoryHub,
    clock: ScriptedClock,
    jammed: Arc<AtomicBool>,
    shared_jammed: Arc<AtomicBool>,
    ran: Arc<Mutex<Vec<String>>>,
}

fn nakked(h: &MemoryHub, id: &str) -> bool {
    h.stored().iter().any(|m| {
        serde_json::from_slice::<serde_json::Value>(&m.bytes)
            .ok()
            .is_some_and(|v| v["env"]["id"] == id)
            && h.events(&m.place).iter().any(|e| matches!(e, Ev::Nak(_)))
    })
}

#[async_trait]
impl Unit for ReviewUnit {
    async fn lane(&self, _: &Ctx, m: &Message) -> crate::hub::Result<Option<String>> {
        Ok(m.body["lane"].as_str().map(str::to_owned))
    }

    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        if m.env.kind == "req.worker.slow" {
            let _ = ctx.hub.doc_get("doc.worker.gate.slow").await;
        }
        Reply::done()
    }

    async fn handle(&self, _: &Ctx, m: &Message) -> Handled {
        if self.shared_jammed.load(Ordering::SeqCst) {
            return Handled::Stuck("shared".into());
        }
        self.ran.lock().unwrap().push(m.env.id.clone());
        Handled::Done
    }

    async fn step(&self, _: &Ctx, lane: &Lane, cause: &Cause) -> Handled {
        match cause {
            Cause::Message(m) => {
                if m.body["jam"] == true && self.jammed.load(Ordering::SeqCst) {
                    return Handled::Stuck("jammed".into());
                }
                if m.body["watch"] == true {
                    let out = vec![Effect::Watch {
                        tag: "w".into(),
                        doc: "doc.other.trigger".into(),
                    }];
                    lane.commit(&1u64, out).await.unwrap();
                } else if m.body["doubt_unskip"] == true {
                    self.hub.cut("evt.worker.unskip-doubt", 0);
                    let out = vec![Effect::Publish(Draft::new(
                        "evt.worker.unskip-doubt",
                        json!(1),
                    ))];
                    assert!(lane.commit(&1u64, out).await.is_err());
                    self.clock.advance(chrono::Duration::days(15));
                    assert!(lane.commit(&2u64, vec![]).await.is_err());
                    return Handled::Refused("doubt".into());
                } else if m.body["doubt_done"] == true {
                    let committed: bool = lane.state().unwrap();
                    if !committed {
                        self.hub.cut("evt.worker.done-doubt", 0);
                        let out = vec![Effect::Publish(Draft::new(
                            "evt.worker.done-doubt",
                            json!(1),
                        ))];
                        assert!(lane.commit(&true, out).await.is_err());
                        return Handled::Stuck("temp".into());
                    }
                    return Handled::Done;
                }
                self.ran.lock().unwrap().push(m.env.id.clone());
                Handled::Done
            }
            Cause::Changed { tag, .. } => {
                self.ran.lock().unwrap().push(format!("changed:{tag}"));
                Handled::Done
            }
            _ => Handled::Done,
        }
    }
}

impl ReviewUnit {
    fn new(hub: &MemoryHub, clock: &ScriptedClock, jammed: bool) -> Self {
        Self {
            hub: hub.clone(),
            clock: clock.clone(),
            jammed: Arc::new(AtomicBool::new(jammed)),
            shared_jammed: Arc::new(AtomicBool::new(false)),
            ran: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

async fn spawn_deferred_unskip(
    hub: &MemoryHub,
    clock: &ScriptedClock,
    req_id: &str,
    msg_id: &str,
) -> tokio::task::JoinHandle<Answer> {
    let op = hub.connect("operator");
    let until = clock.now() + chrono::Duration::minutes(5);
    let draft = Draft::new(
        "req.worker.override",
        json!({ "way": "unskip", "item": { "id": msg_id }, "reason": "mended" }),
    )
    .id(req_id);
    let req = tokio::spawn(async move { op.request(draft, until).await.unwrap() });
    hub.until(|h| nakked(h, req_id)).await;
    req
}

async fn jam_and_skip(
    hub: &MemoryHub,
    running: &mut crate::service::Running,
    id: &str,
    body: serde_json::Value,
) {
    send(hub, "evt.worker.task", id, body).await;
    running.wait(|s| s.held_lanes.contains_key("a")).await;
    let skip = json!({ "way": "skip", "item": { "id": id }, "reason": "jammed" });
    assert_eq!(ask(hub, "req.worker.override", skip).await, Reply::done());
    running.wait(|s| s.held_lanes.is_empty()).await;
}

#[tokio::test]
async fn unskip_defers_when_lane_or_shared_held_and_syncs_doubt() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.override", &["operator"]);
    let unit = ReviewUnit::new(&hub, &clock, true);
    let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
        .boot(clock.now(), None)
        .consume(&["evt.worker.task", "evt.worker.shared"])
        .start(unit.clone())
        .await
        .unwrap();

    jam_and_skip(&hub, &mut running, "a1", json!({"lane": "a", "jam": true})).await;

    // Hold lane `a` on `a2`, then send unskip for `a1`: it must defer (nak) until `a2` clears.
    send(
        &hub,
        "evt.worker.task",
        "a2",
        json!({"lane": "a", "jam": true}),
    )
    .await;
    running.wait(|s| s.held_lanes.contains_key("a")).await;
    let req = spawn_deferred_unskip(&hub, &clock, "unskip-a1", "a1").await;
    assert!(unit.ran.lock().unwrap().is_empty());

    unit.jammed.store(false, Ordering::SeqCst);
    clock.advance(chrono::Duration::seconds(30));
    running.wait(|s| s.held_lanes.is_empty()).await;
    clock.advance(chrono::Duration::seconds(30));
    let Answer::Reply(rep) = req.await.unwrap() else {
        panic!("expected reply");
    };
    assert_eq!(Reply::of(&rep.body).unwrap().1, Reply::done());
    assert_eq!(*unit.ran.lock().unwrap(), ["a2", "a1"]);

    // Shared-lane hold also defers unskip.
    unit.jammed.store(true, Ordering::SeqCst);
    jam_and_skip(&hub, &mut running, "a3", json!({"lane": "a", "jam": true})).await;
    unit.jammed.store(false, Ordering::SeqCst);
    unit.shared_jammed.store(true, Ordering::SeqCst);
    send(&hub, "evt.worker.shared", "s1", json!({})).await;
    running.wait(|s| s.stuck.is_some()).await;

    let req = spawn_deferred_unskip(&hub, &clock, "unskip-a3", "a3").await;
    assert!(!unit.ran.lock().unwrap().contains(&"a3".into()));
    unit.shared_jammed.store(false, Ordering::SeqCst);
    clock.advance(chrono::Duration::seconds(30));
    running.wait(|s| s.stuck.is_none()).await;
    clock.advance(chrono::Duration::seconds(30));
    let Answer::Reply(rep) = req.await.unwrap() else {
        panic!("expected reply");
    };
    assert_eq!(Reply::of(&rep.body).unwrap().1, Reply::done());

    // Doubt entered during unskip must update Status::held_lanes.
    unit.jammed.store(true, Ordering::SeqCst);
    jam_and_skip(
        &hub,
        &mut running,
        "a4",
        json!({"lane": "a", "jam": true, "doubt_unskip": true}),
    )
    .await;
    unit.jammed.store(false, Ordering::SeqCst);
    let op = hub.connect("operator");
    let until = clock.now() + chrono::Duration::days(20);
    let unskip4 = Draft::new(
        "req.worker.override",
        json!({ "way": "unskip", "item": { "id": "a4" }, "reason": "mended" }),
    );
    let Answer::Reply(rep) = op.request(unskip4, until).await.unwrap() else {
        panic!("expected reply");
    };
    assert_eq!(Reply::of(&rep.body).unwrap().1.state, State::Refused);
    running.wait(|s| s.held_lanes.contains_key("a")).await;
    running.stop().await.unwrap();
}

#[tokio::test]
async fn waits_run_during_serial_request_and_warn_override_ignores_host_file() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.slow", &["operator"]);
    hub.only("req.worker.health", &["operator"]);
    let unit = ReviewUnit::new(&hub, &clock, false);
    let dir = crate::testing::hub_process::OwnedDir::new("kit-warn-override").unwrap();
    let file = dir.path().join("host.toml");
    std::fs::write(&file, "[kit]\nlane_warn = 0\n").unwrap();
    let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
        .boot(clock.now(), None)
        .host_file(&file)
        .lane_warn(5)
        .consume(&["evt.worker.task"])
        .start(unit.clone())
        .await
        .unwrap();

    send(
        &hub,
        "evt.worker.task",
        "m1",
        json!({"lane": "a", "watch": true}),
    )
    .await;
    running.wait(|s| s.handled.len() == 1).await;

    // Finding 6: Service::lane_warn(5) ignores invalid host-file lane_warn = 0.
    let check = health_check(&hub, "lanes").await.unwrap();
    assert_eq!(check["level"], serde_json::to_value(Level::Ok).unwrap());
    assert_eq!(check["detail"], "1 open (limit 5)");

    let writes_before = hub.writes().len();
    let g_slow = hub.gate("get:doc.worker.gate.slow");
    let slow_req = tokio::spawn({
        let hub = hub.clone();
        async move { ask(&hub, "req.worker.slow", json!({})).await }
    });
    g_slow.reached().await;
    hub.connect("other")
        .doc_create("doc.other.trigger", json!(1))
        .await
        .unwrap();
    hub.until(|h| {
        h.writes()[writes_before..].iter().any(|w| {
            w.name == "doc.worker.lane.a" && !w.value["entries"].as_array().unwrap().is_empty()
        })
    })
    .await;
    g_slow.open();
    assert_eq!(slow_req.await.unwrap(), Reply::done());
    hub.until(|_| unit.ran.lock().unwrap().contains(&"changed:w".into()))
        .await;
    running.stop().await.unwrap();
}

#[tokio::test]
async fn doubt_in_done_holds_only_that_lane_and_startup_holds_block_ready() {
    let (hub, clock) = MemoryHub::scripted();
    let unit = ReviewUnit::new(&hub, &clock, false);
    let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
        .boot(clock.now(), None)
        .consume(&["evt.worker.task"])
        .start(unit)
        .await
        .unwrap();

    send(
        &hub,
        "evt.worker.task",
        "d1",
        json!({"lane": "d", "doubt_done": true}),
    )
    .await;
    running.wait(|s| s.held_lanes.contains_key("d")).await;
    clock.advance(chrono::Duration::days(15));
    hub.until(|h| {
        h.writes()
            .iter()
            .any(|w| w.name == "doc.worker.lane.d" && !w.value["out"]["doubt"].is_null())
    })
    .await;
    send(&hub, "evt.worker.task", "b1", json!({"lane": "b"})).await;
    running
        .wait(|s| s.held_lanes.contains_key("d") && s.handled.iter().any(|(_, id, _)| id == "b1"))
        .await;
    running.stop().await.unwrap();

    // Startup held lane prevents Telling from sending READY=1 until cleared.
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.health", &["operator"]);
    let worker: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
    let p = send(&hub, "evt.worker.task", "h1", json!({"lane": "h"})).await;
    let msg = worker.read_at(&p).await.unwrap().unwrap();
    let lh = Lane::open(worker.clone(), "worker", "h").await.unwrap();
    lh.take(&msg).await.unwrap();
    lh.hold("broken").await.unwrap();
    drop(lh);

    let (scm_host, mut told) = scm::Host::watch_running();
    let mut svc = Service::new("worker", "v1", worker.clone()).boot(clock.now(), None);
    svc.notify = Some(ready::Target::Scm(scm_host));
    let mut running = svc.start(Keyed::default()).await.unwrap();
    running.wait(|s| s.held_lanes.contains_key("h")).await;
    assert_eq!(
        health_check(&hub, "lanes").await.unwrap()["level"],
        serde_json::to_value(Level::Fail).unwrap()
    );
    assert!(!*told.borrow());

    clock.advance(chrono::Duration::seconds(30));
    running.wait(|s| s.held_lanes.is_empty()).await;
    clock.advance(chrono::Duration::seconds(5));
    told.wait_for(|&v| v).await.unwrap();
    running.stop().await.unwrap();
}
