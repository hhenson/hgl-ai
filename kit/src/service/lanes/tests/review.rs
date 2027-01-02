use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::{Keyed, ask, health_check, send, start};
use crate::clock::Clock as _;
use crate::hub::memory::{Ev, MemoryHub};
use crate::hub::{Answer, Draft, Hub};
use crate::journal::{Cause, Effect, Lane};
use crate::service::{Ctx, Handled, Service, Unit};
use crate::way::{Level, Reply};

#[tokio::test]
async fn held_retry_while_busy_does_not_starve_and_held_empty_lane_recovers() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.health", &["operator"]);
    let unit = Keyed {
        gate_doc: Some("doc.worker.gate".into()),
        ..Keyed::default()
    };
    unit.jammed.store(true, Ordering::SeqCst);
    let mut running = start(&hub, unit.clone()).await;

    send(
        &hub,
        "evt.worker.task",
        "a1",
        json!({"lane": "a", "jam": true}),
    )
    .await;
    running.wait(|s| s.held_lanes.contains_key("a")).await;

    let g_b1 = hub.gate("get:doc.worker.gate.b1");
    send(&hub, "evt.worker.task", "b1", json!({"lane": "b"})).await;
    g_b1.reached().await;

    // Lane `a`'s retry time passes while `b1` occupies the single lane slot.
    clock.advance(chrono::Duration::seconds(60));
    let check = health_check(&hub, "lanes").await.unwrap();
    assert_eq!(check["level"], serde_json::to_value(Level::Fail).unwrap());
    let p_c1 = send(&hub, "evt.worker.task", "c1", json!({"lane": "c"})).await;
    hub.until(|h| h.events(&p_c1) == [Ev::Ack]).await;

    unit.jammed.store(false, Ordering::SeqCst);
    g_b1.open();
    running
        .wait(|s| s.held_lanes.is_empty() && s.handled.len() == 3)
        .await;
    running.stop().await.unwrap();

    // A pre-existing held lane with no entries must not spin, and retries once an entry arrives.
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.health", &["operator"]);
    let worker: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
    let empty = Lane::open(worker, "worker", "empty").await.unwrap();
    empty.hold("stuck-empty").await.unwrap();
    drop(empty);

    let unit = Keyed::default();
    let mut running = start(&hub, unit.clone()).await;
    running.wait(|s| s.held_lanes.contains_key("empty")).await;
    clock.advance(chrono::Duration::seconds(60));
    let check = health_check(&hub, "lanes").await.unwrap();
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("empty: stuck-empty")
    );

    let p_e1 = send(&hub, "evt.worker.task", "e1", json!({"lane": "empty"})).await;
    hub.until(|h| h.events(&p_e1) == [Ev::Ack]).await;
    clock.advance(chrono::Duration::seconds(30));
    running
        .wait(|s| s.held_lanes.is_empty() && s.handled.len() == 1)
        .await;
    assert_eq!(*unit.ran.lock().unwrap(), ["e1"]);
    running.stop().await.unwrap();
}

#[derive(Clone, Default)]
struct WakeUnit {
    jammed: Arc<AtomicBool>,
    ran: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Unit for WakeUnit {
    async fn step(&self, _: &Ctx, _: &Lane, cause: &Cause) -> Handled {
        if let Cause::Wake { tag } = cause {
            if self.jammed.load(Ordering::SeqCst) {
                return Handled::Stuck(format!("jammed {tag}"));
            }
            self.ran.lock().unwrap().push(tag.clone());
        }
        Handled::Done
    }
}

async fn cut_skip_and_crash(
    hub: &MemoryHub,
    clock: &crate::clock::ScriptedClock,
    req_id: &str,
    item_id: &str,
    lane: &str,
    running: super::super::super::Running,
) -> tokio::task::JoinHandle<Answer> {
    hub.cut(&format!("doc.worker.override.{req_id}"), 0);
    let op = hub.connect("operator");
    let skip = Draft::new(
        "req.worker.override",
        json!({ "way": "skip", "item": { "id": item_id }, "reason": "jammed" }),
    )
    .id(req_id);
    let until = clock.now() + chrono::Duration::minutes(2);
    let req = tokio::spawn(async move { op.request(skip, until).await.unwrap() });
    let lane_doc = format!("doc.worker.lane.{lane}");
    hub.until(|h| {
        h.writes()
            .iter()
            .any(|w| w.name == lane_doc && !w.value["skipped"].is_null())
    })
    .await;
    assert!(running.stop().await.is_err());
    req
}

#[tokio::test]
async fn skip_by_lane_key_and_entry_replay_and_past_stuck() {
    // 1. Skip by lane key on a held Cause::Message writes an aside and allows unskip.
    let (hub, _) = MemoryHub::scripted();
    hub.only("req.worker.override", &["operator"]);
    let unit = Keyed::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let mut running = start(&hub, unit.clone()).await;

    send(
        &hub,
        "evt.worker.task",
        "a1",
        json!({"lane": "a", "jam": true}),
    )
    .await;
    running.wait(|s| s.held_lanes.contains_key("a")).await;
    let skip = json!({ "way": "skip", "item": { "id": "a" }, "reason": "jammed" });
    assert_eq!(ask(&hub, "req.worker.override", skip).await, Reply::done());
    running
        .wait(|s| s.held_lanes.is_empty() && s.handled.len() == 1)
        .await;
    assert!(
        hub.connect("worker")
            .doc_get("doc.worker.aside.a1")
            .await
            .unwrap()
            .is_some()
    );

    unit.jammed.store(false, Ordering::SeqCst);
    let unskip = json!({ "way": "unskip", "item": { "id": "a1" }, "reason": "mended" });
    assert_eq!(
        ask(&hub, "req.worker.override", unskip).await,
        Reply::done()
    );
    assert_eq!(*unit.ran.lock().unwrap(), ["a1"]);
    running.stop().await.unwrap();

    // 2. Non-message skip replayed after skip_done (before override record) is idempotent
    //    and must not pop the second held wake entry.
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.override", &["operator"]);
    let worker: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
    let lw = Lane::open(worker.clone(), "worker", "w").await.unwrap();
    let due = clock.now() + chrono::Duration::seconds(5);
    let wakes = vec![
        Effect::Wake {
            tag: "w1".into(),
            at: due,
        },
        Effect::Wake {
            tag: "w2".into(),
            at: due,
        },
    ];
    lw.commit(&0u64, wakes).await.unwrap();
    drop(lw);

    let wunit = WakeUnit::default();
    wunit.jammed.store(true, Ordering::SeqCst);
    let mut r1 = Service::new("worker", "v1", worker.clone())
        .boot(clock.now(), None)
        .start(wunit.clone())
        .await
        .unwrap();
    clock.set(due);
    r1.wait(|s| s.held_lanes.contains_key("w")).await;

    let req = cut_skip_and_crash(&hub, &clock, "skip-w1", "w", "w", r1).await;

    let mut r2 = Service::new("worker", "v1", worker.clone())
        .boot(clock.now(), None)
        .start(wunit.clone())
        .await
        .unwrap();
    let Answer::Reply(rep) = req.await.unwrap() else {
        panic!("expected reply");
    };
    assert_eq!(Reply::of(&rep.body).unwrap().1, Reply::done());
    wunit.jammed.store(false, Ordering::SeqCst);
    clock.advance(chrono::Duration::seconds(30));
    r2.wait(|s| s.held_lanes.is_empty()).await;
    hub.until(|_| *wunit.ran.lock().unwrap() == ["w2"]).await;
    r2.stop().await.unwrap();

    // 3. Replaying a lane message skip after lane removal ignores an older Hold::Past stuck doc.
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.worker.override", &["operator"]);
    let unit = Keyed::default();
    unit.shared_jammed.store(true, Ordering::SeqCst);
    let mut r1 = start(&hub, unit.clone()).await;
    send(&hub, "evt.worker.shared", "p1", json!({})).await;
    r1.wait(|s| s.stuck.is_some()).await;
    unit.shared_jammed.store(false, Ordering::SeqCst);
    clock.advance(chrono::Duration::seconds(30));
    r1.wait(|s| s.stuck.is_none() && s.handled.len() == 1).await;

    clock.advance(chrono::Duration::hours(25));
    unit.jammed.store(true, Ordering::SeqCst);
    send(
        &hub,
        "evt.worker.task",
        "p1",
        json!({"lane": "p", "jam": true}),
    )
    .await;
    r1.wait(|s| s.held_lanes.contains_key("p")).await;
    let req = cut_skip_and_crash(&hub, &clock, "skip-p1", "p1", "p", r1).await;

    // Remove the lane document so replay must take the SkipTarget::None fallback.
    let worker = hub.connect("worker");
    let lane_doc = worker.doc_get("doc.worker.lane.p").await.unwrap().unwrap();
    worker
        .doc_delete("doc.worker.lane.p", lane_doc.revision)
        .await
        .unwrap();

    let r2 = start(&hub, unit.clone()).await;
    let Answer::Reply(rep) = req.await.unwrap() else {
        panic!("expected reply");
    };
    assert_eq!(Reply::of(&rep.body).unwrap().1, Reply::done());
    r2.stop().await.unwrap();
}
