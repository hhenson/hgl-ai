//! Scripted hub, no processes. Drive the same handler as the service.
use hgl_ai_kit::{Ctx, Handled, Message, Place, Unit, hub::memory::MemoryHub};
use hgl_ai_state::{Projector, command};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

fn example(id: &str, name: &str) -> Value {
    let owner = if id.starts_with("evt.") {
        id.split('.').nth(1).unwrap()
    } else if id.starts_with("override.state") {
        "state"
    } else {
        "common"
    };
    serde_json::from_slice(
        &std::fs::read(format!(
            "../../contracts/{owner}/{id}.examples/ok/{name}.json"
        ))
        .unwrap(),
    )
    .unwrap()
}
fn msg(mut v: Value, seq: u64) -> Message {
    v["env"]["id"] = json!(format!("event-{seq}"));
    Message::decode(&serde_json::to_vec(&v).unwrap(), Place::new("EVT", seq)).unwrap()
}
fn context() -> (MemoryHub, Ctx) {
    let (bus, _) = MemoryHub::scripted();
    let ctx = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    (bus, ctx)
}
async fn apply(p: &Projector, c: &Ctx, v: Value, seq: u64) {
    assert_eq!(
        p.handle(c, &msg(v, seq)).await,
        Handled::Done,
        "place {seq}"
    );
}
async fn get(c: &Ctx, k: &str) -> Value {
    c.hub
        .doc_get(&format!("doc.state.{k}"))
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("missing {k}"))
        .value
}
async fn picture(c: &Ctx) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    for key in c.hub.doc_keys("doc.state.").await.unwrap() {
        if key.starts_with("doc.state.event.") {
            continue;
        }
        let d = c.hub.doc_get(&key).await.unwrap().unwrap();
        assert!(d.value["folded"]["place"].is_u64() && d.value["folded"]["id"].is_string());
        map.insert(key, d.value);
    }
    map
}

#[tokio::test]
async fn every_document_replays_after_deletion_and_unskip_in_stream_order() {
    let (bus, c) = context();
    let events = [
        example("evt.forge.issue.v1", "opened-with-text"),
        example("evt.forge.issue.v1", "edited-with-text"),
        example("evt.forge.pr.v1", "read"),
        example("evt.bridge.host.v1", "host"),
        example("evt.bridge.seat.v1", "bound"),
        example("evt.bridge.note.v1", "taken"),
        example("evt.bridge.turn.v2", "started"),
        example("evt.bridge.turn.v2", "ended"),
        example("override-record.v1", "merge-done"),
    ];
    let p = Projector::default();
    for (i, v) in events.iter().enumerate() {
        apply(&p, &c, v.clone(), i as u64 + 1).await;
    }
    let first = picture(&c).await;
    for kind in ["task", "timeline", "thread", "pr", "host", "seat", "unit"] {
        assert!(
            first
                .keys()
                .any(|k| k.starts_with(&format!("doc.state.{kind}."))),
            "{kind}"
        );
    }
    assert!(!get(&c, "host.host-a").await.to_string().contains("path"));
    let history = get(&c, "timeline.demo.12").await;
    assert!(!history.to_string().contains("preview"));
    assert_eq!(history["rows"][3]["change"]["to"], "CODING");
    bus.drop_docs();
    let p = Projector::default();
    for i in [0, 2, 3, 4, 5, 7, 8, 1, 6, 6] {
        apply(&p, &c, events[i].clone(), i as u64 + 1).await;
    }
    assert_eq!(first, picture(&c).await);
}

#[tokio::test]
async fn replay_after_exact_write_keeps_the_last_slot_without_a_tree() {
    let (bus, c) = context();
    let event = example("evt.coordinator.decision.v2", "assign");
    bus.cut("doc.state.task.hgl-ai.2399", 0);
    assert!(matches!(
        Projector::default()
            .handle(&c, &msg(event.clone(), 1))
            .await,
        Handled::Stuck(_)
    ));
    let p = Projector::default();
    apply(&p, &c, event.clone(), 1).await;
    apply(&p, &c, event, 1).await;
    let task = get(&c, "task.hgl-ai.2399").await;
    assert_eq!(task["slot"]["seq"], 88010);
    assert_eq!(task["pending"][0]["in_flight"], true);
    assert_eq!(
        get(&c, "timeline.hgl-ai.2399").await["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn table_round_trip() {
    let (_, c) = context();
    let p = Projector::default();
    let mut events = Vec::new();
    for line in include_str!("fixtures/coord-batch.prs").lines().skip(2) {
        let cols: Vec<_> = line.split('\t').collect();
        if cols[0] == "# pr" {
            let last: &mut Value = events.last_mut().unwrap();
            last["body"]["counts"] = json!({"passed":cols[3].parse::<u64>().unwrap(),"total":cols[4].parse::<u64>().unwrap()});
            continue;
        }
        let mut v = example("evt.forge.pr.v1", "read");
        v["env"]["about"] =
            json!({"repo":cols[0],"pr":cols[1].parse::<u64>().unwrap(),"head":cols[2]});
        v["body"] = json!({"kind":"pull-request-read","draft":cols[3]=="draft","bot":cols[4],"unresolved":cols[5].parse::<u64>().unwrap(),"checks":cols[6],"later":true});
        events.push(v);
    }
    for (i, v) in events.into_iter().enumerate() {
        apply(&p, &c, v, i as u64 + 1).await;
    }
    assert_eq!(c.hub.doc_keys("doc.state.pr.").await.unwrap().len(), 6);
    let row = get(&c, "pr.alpha.11").await;
    assert_eq!(row["detail"]["counts"], json!({"passed":3,"total":3}));
    assert!(row.get("later").is_none());
    assert!(get(&c, "pr.alpha.13").await.get("detail").is_none());
}

#[tokio::test]
async fn a_push_the_train_has_not_read_is_not_would_merge() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 1).await;
    apply(&p, &c, example("evt.lander.status.v1", "missing-gate"), 2).await;
    assert_eq!(get(&c, "pr.hgl-ai.2410").await["waits"]["on"], "gate");
    let push = example("evt.forge.pr.v1", "synchronized");
    apply(&p, &c, push.clone(), 3).await;
    apply(&p, &c, example("evt.lander.status.v1", "missing-gate"), 4).await;
    let row = get(&c, "pr.hgl-ai.2410").await;
    assert_eq!(row["head"], push["env"]["about"]["head"]);
    assert!(row.get("waits").is_none() && row.get("detail").is_none());
    assert_eq!(row["folded"]["place"], 3);
}

#[tokio::test]
async fn rebuild_rewrites_only_the_named_record() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 1).await;
    let key = "doc.state.pr.hgl-ai.2410";
    let d = c.hub.doc_get(key).await.unwrap().unwrap();
    c.hub
        .doc_update(key, json!({"corrupt":true}), d.revision)
        .await
        .unwrap();
    let r = msg(example("override.state.v1", "rebuild"), 2);
    let ov = serde_json::from_value(r.body.clone()).unwrap();
    let hgl_ai_kit::WayOutcome::Done(change) = p.way(&c, &r, &ov).await else {
        panic!()
    };
    assert_eq!(change.before.unwrap()["corrupt"], true);
    assert_eq!(change.after.unwrap(), d.value);
    assert_eq!(get(&c, "pr.hgl-ai.2410").await, d.value);
}

#[tokio::test]
async fn review_and_finding_before_the_task_link_keep_their_places() {
    let (_, c) = context();
    let p = Projector::default();
    let mut ready = example("evt.roles.ready.v1", "ready");
    ready["env"]["about"] = json!({"repo":"demo","pr":18,"issue":17,"head":"a".repeat(40)});
    apply(
        &p,
        &c,
        example("evt.forge.review.v1", "changes-with-text"),
        1,
    )
    .await;
    apply(&p, &c, example("evt.forge.comment.v1", "finding"), 2).await;
    apply(&p, &c, ready, 3).await;
    let thread = get(&c, "thread.demo.17").await;
    assert_eq!(thread["reviews"][0]["findings"][0]["id"], 502);
    assert_eq!(thread["folded"]["place"], 2);
    assert_eq!(get(&c, "timeline.demo.17").await["rows"][0]["place"], 1);
    let mut deleted = example("evt.forge.comment.v1", "deleted");
    deleted["env"]["about"] = json!({"repo":"demo","pr":18});
    deleted["body"]["number"] = json!(18);
    deleted["body"]["comment"] = json!(502);
    apply(&p, &c, deleted, 4).await;
    assert!(
        get(&c, "thread.demo.17").await["reviews"][0]
            .get("findings")
            .is_none()
    );
}

#[tokio::test]
async fn state_priority_and_cost_are_read_from_the_producers() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.tester.run.v1", "custom-started"), 1).await;
    apply(&p, &c, example("evt.builder.progress.v1", "step-starts"), 2).await;
    let cost = example("evt.usage.cost.v1", "two-workers-one-bound-again");
    apply(&p, &c, cost.clone(), 3).await;
    let row = get(&c, "task.hgl-ai.2448").await;
    assert_eq!(row["cost"], cost["body"]["cost"]);
    assert_eq!(row["state"]["name"], "BUILDING");
    assert_eq!(row["state"]["place"], 2);
    assert_eq!(row["workers"][0]["number"], 2);
    let status = command::run(c.hub.as_ref(), &["status".into()])
        .await
        .unwrap();
    assert!(status.text.contains("claude-opus-5-5@claude-b"));
}

#[tokio::test]
async fn zero_head_cannot_end_a_task() {
    let (_, c) = context();
    let mut v = example("evt.lander.landed.v1", "by-rules");
    v["env"]["about"]["head"] = json!("0".repeat(40));
    assert!(matches!(
        Projector::default().handle(&c, &msg(v, 1)).await,
        Handled::Refused(_)
    ));
    assert!(picture(&c).await.is_empty());
}

#[tokio::test]
async fn holds_the_next_main_until_the_lander_names_it() {
    let (_, c) = context();
    let p = Projector::default();
    let mut attempt = example("evt.builder.not_run.v1", "no-builder");
    let mut status = example("evt.lander.status.v1", "missing-gate");
    let a = "1".repeat(40);
    let b = "2".repeat(40);
    attempt["body"]["base_sha"] = json!(a);
    apply(&p, &c, attempt.clone(), 1).await;
    attempt["body"]["base_sha"] = json!(b);
    attempt["body"]["id"] = json!("20261218-172959-aaaaaa");
    apply(&p, &c, attempt.clone(), 2).await;
    let key = "pr.hgl-ai.2420";
    let row = get(&c, key).await;
    assert_eq!(row["waits"]["main"], a);
    assert_eq!(row["gate_held"][0]["main"], b);
    status["env"]["about"] = attempt["env"]["about"].clone();
    status["body"]["pr"] = json!(2420);
    status["body"]["head"] = attempt["env"]["about"]["head"].clone();
    status["body"]["main"] = json!(b);
    apply(&p, &c, status, 3).await;
    let row = get(&c, key).await;
    assert_eq!(row["waits"]["main"], b);
    assert_eq!(row["waits"]["platforms"][0]["platform"], "linux-arm64");
    assert!(row.get("gate_held").is_none());
    let mut replacement = attempt.clone();
    replacement["body"]["purpose"] = json!("iterate");
    replacement["body"]["replaces"] = attempt["body"]["id"].clone();
    replacement["body"]["id"] = json!("20261218-172959-bbbbbb");
    apply(&p, &c, replacement, 4).await;
    apply(&p, &c, attempt, 5).await;
    let row = get(&c, key).await;
    assert!(row["waits"].get("result").is_none());
    assert_eq!(row["gate_replaced"][0], "20261218-172959-aaaaaa");
}

#[tokio::test]
async fn a_cleared_worker_keeps_its_binding_until_the_old_copy_is_released() {
    let (_, c) = context();
    let p = Projector::default();
    let mut bound = example("evt.bridge.seat.v1", "bound");
    bound["body"]["seat"]["issue"] = json!(20);
    bound["body"]["task"]["issue"] = json!(20);
    apply(&p, &c, bound, 1).await;
    apply(&p, &c, example("evt.bridge.seat.v1", "cleared-pending"), 2).await;
    let key = "seat.worker.impl.demo.20";
    assert_eq!(get(&c, key).await["pending"][0]["number"], 1);
    apply(&p, &c, example("evt.bridge.seat.v1", "released"), 3).await;
    let s = get(&c, key).await;
    assert_eq!(s["pending"], json!([]));
    assert_eq!(s["binding"]["number"], 2);
    assert_eq!(s["state"], "cleared");
}

#[tokio::test]
async fn override_keeps_the_aside_at_its_original_place_until_unskip() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 1).await;
    let mut v = example("override-record.v1", "skip-done");
    v["body"]["item"]["id"] = json!("event-1");
    v["body"]["aside"] = json!("event-1");
    apply(&p, &c, v.clone(), 2).await;
    let u = get(&c, "unit.state").await;
    assert_eq!(u["aside"][0]["place"]["seq"], 1);
    assert_eq!(u["aside"][0]["since"]["seq"], 2);
    v["body"]["way"] = json!("unskip");
    v["body"]["request"] = json!("give-again");
    apply(&p, &c, v, 3).await;
    let u = get(&c, "unit.state").await;
    assert_eq!(u["overrides"].as_array().unwrap().len(), 2);
    assert!(u.get("aside").is_none());
}

#[tokio::test]
async fn expiry_uses_the_hub_clock() {
    use hgl_ai_kit::Hub;
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({"timeline_kept":"5m"}))
        .await
        .unwrap();
    apply(
        &Projector::default(),
        &c,
        example("evt.forge.issue.v1", "closed"),
        1,
    )
    .await;
    let args = ["status".into(), "hgl-ai#2385".into()];
    assert!(command::run(c.hub.as_ref(), &args).await.is_ok());
    clock.advance(chrono::Duration::minutes(5));
    assert!(command::run(c.hub.as_ref(), &args).await.is_err());
}

#[tokio::test]
async fn a_task_counts_once_from_assignment_through_rework_and_landing() {
    let (_, c) = context();
    let p = Projector::default();
    let mut assign = example("evt.coordinator.decision.v2", "assign");
    assign["env"]["about"] = json!({"repo":"demo","issue":12});
    assign["body"]["to"] = json!("seat-a");
    assign["body"]["note"]["seq"] = json!(115923);
    assign["body"]["note"]["id"] = json!("note-0007-7c1e");
    apply(&p, &c, example("evt.bridge.turn.v2", "started"), 1).await;
    apply(&p, &c, assign, 2).await;
    let key = "task.demo.12";
    let row = get(&c, key).await;
    assert_eq!(row["pending"][0]["class"], "complex");
    assert!(row["pending"][0].get("in_flight").is_none());
    apply(&p, &c, example("evt.bridge.turn.v2", "ended"), 3).await;
    apply(&p, &c, example("evt.roles.ready.v1", "ready"), 4).await;
    assert_eq!(get(&c, key).await["slot"]["seq"], 115923);
    let mut landed = example("evt.lander.landed.v1", "by-rules");
    landed["env"]["about"] = example("evt.roles.ready.v1", "ready")["env"]["about"].clone();
    apply(&p, &c, landed, 5).await;
    let row = get(&c, key).await;
    assert_eq!(row["landed"]["place"], 5);
    assert!(row.get("slot").is_none());
    let mut resend = example(
        "evt.coordinator.decision.v2",
        "v3-sendback-to-a-bound-worker",
    );
    resend["env"]["about"] = json!({"repo":"demo","issue":12});
    resend["body"]["worker"] = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    apply(&p, &c, resend, 6).await;
    assert_eq!(get(&c, key).await["slot"]["seq"], 121186);
    apply(&p, &c, example("evt.bridge.turn.v2", "started"), 7).await;
    assert_eq!(get(&c, key).await["state"]["name"], "FIXING");
}

#[tokio::test]
async fn a_host_heartbeat_replaces_the_inventory_and_task_trees() {
    let (_, c) = context();
    let p = Projector::default();
    let host = example("evt.bridge.host.v1", "host");
    let mut inventory = host["body"]["trees"].clone();
    inventory[0].as_object_mut().unwrap().remove("path");
    apply(&p, &c, host, 1).await;
    assert_eq!(get(&c, "host.host-a").await["tree_inventory"], inventory);
    assert_eq!(get(&c, "task.demo.7").await["trees"][0]["seat"], "seat-b");
    apply(&p, &c, example("evt.bridge.host.v1", "probe-failed"), 2).await;
    let host = get(&c, "host.host-a").await;
    assert_eq!(host["tree_inventory"], json!([]));
    assert_eq!(host["trees"], json!([]));
    assert!(get(&c, "task.demo.7").await.get("trees").is_none());
}

#[tokio::test]
async fn deleting_a_comment_clears_the_obsolete_thread_part() {
    let (_, c) = context();
    let p = Projector::default();
    let mut v = example("evt.forge.comment.v1", "created-with-text");
    v["body"]["body"] = json!("a".repeat(256 * 1024));
    for seq in 1..=3 {
        v["body"]["comment"] = json!(seq);
        apply(&p, &c, v.clone(), seq).await;
    }
    assert_eq!(get(&c, "thread.demo.17").await["parts"], 2);
    assert_eq!(get(&c, "thread.demo.17.2").await["comments"][0]["id"], 3);
    v["body"] = json!({"kind":"comment-deleted","number":17,"comment":3});
    apply(&p, &c, v, 4).await;
    assert_eq!(get(&c, "thread.demo.17").await["parts"], 1);
    let old = get(&c, "thread.demo.17.2").await;
    assert!(old.get("comments").is_none());
    assert_eq!(old["folded"]["place"], 4);
}
