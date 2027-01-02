// Scripted hub, no processes. Drive the same handler as the service.
use hgl_ai_kit::{Ctx, Handled, Message, Place, Unit, hub::memory::MemoryHub};
use hgl_ai_state::{HostVersion, Projector, command, program::Program};
use serde_json::{Value, json};
use std::{collections::BTreeMap, ffi::OsString, sync::Arc};

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/staged.rs"]
mod staged;

fn example(id: &str, name: &str) -> Value {
    let owner = if ["evt.", "req.", "doc."]
        .iter()
        .any(|kind| id.starts_with(kind))
    {
        id.split('.').nth(1).unwrap()
    } else if id.starts_with("override.state") {
        "state"
    } else {
        "common"
    };
    let file = format!("{owner}/{id}.examples/ok/{name}.json");
    serde_json::from_str(&inputs::CONTRACTS[&file]).unwrap()
}
fn msg(mut v: Value, seq: u64) -> Message {
    // The ID of this decision names its thread.
    let id = v["env"]["id"].as_str().unwrap_or_default();
    if !id.starts_with("wait-thread-over-") {
        v["env"]["id"] = json!(format!("event-{seq}"));
    }
    Message::decode(&serde_json::to_vec(&v).unwrap(), Place::new("EVT", seq)).unwrap()
}
/// Names the saved picture of this build.
const HEAD: &str = concat!("picture.head.", env!("HGL_STATE_FOLD"));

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
        // The second is the kit's, which every service writes: no fold makes it.
        // The last are the saved picture and the parts of old events, which are no
        // projection.
        if ["event.", "alive.", "picture.", "past.", "past-list."]
            .iter()
            .any(|own| key.starts_with(&format!("doc.state.{own}")))
        {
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
    let mut bound = example("evt.bridge.seat.v1", "bound");
    bound["body"]["host"] = json!("host-a");
    bound["body"]["binding"]["host"] = json!("host-a");
    bound["body"]["binding"]["number"] = json!(1);
    let events = [
        example("evt.forge.issue.v1", "opened-with-text"),
        example("evt.forge.issue.v1", "edited-with-text"),
        example("evt.forge.pr.v1", "read"),
        example("evt.bridge.host.v1", "host"),
        bound,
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

    let next = msg(example("override.state.v1", "rebuild"), 3);
    let hgl_ai_kit::WayOutcome::Done(unchanged) = p.way(&c, &next, &ov).await else {
        panic!("rebuild of an intact row failed")
    };
    assert_eq!(unchanged.before, unchanged.after);
    assert_eq!(unchanged.revision, change.revision);
    assert_eq!(
        Some(c.hub.doc_get(key).await.unwrap().unwrap().revision.0),
        change.revision
    );
}

#[tokio::test]
async fn review_and_finding_before_the_task_link_keep_their_places() {
    let (_, c) = context();
    let p = Projector::default();
    let mut ready = example("evt.roles.ready.v1", "ready");
    ready["env"]["about"] = json!({"repo":"demo","pr":18,"issue":17,"head":"a".repeat(40)});
    ready["body"]["ready_authors"]["task"]["issue"] = json!(17);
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
async fn status_lists_the_tasks_of_a_repository_and_a_state() {
    use hgl_ai_kit::command::{EXIT_USAGE, exit_code_for};
    let (_, c) = context();
    let p = Projector::default();
    let closed = example("evt.forge.issue.v1", "closed");
    let mut other = closed.clone();
    other["env"]["about"]["repo"] = json!("demo");
    apply(&p, &c, closed, 1).await;
    apply(&p, &c, other, 2).await;
    apply(&p, &c, example("evt.builder.progress.v1", "step-starts"), 3).await;
    // Each tree of a host makes a row of its task.
    let mut host = example("evt.bridge.host.v1", "host");
    host["body"]["trees"] = json!([]);
    apply(&p, &c, host, 4).await;
    let all = command::run(c.hub.as_ref(), &args(&["status"]))
        .await
        .unwrap()
        .value;
    assert_eq!(all["tasks"].as_array().unwrap().len(), 3);
    assert_eq!(all["hosts"].as_array().unwrap().len(), 1);
    let (done, building) = ("hgl-ai#2385", "hgl-ai#2448");
    let cases: [(&[&str], &[&str]); 7] = [
        (&["--repo", "hgl-ai"], &[done, building]),
        (&["--repo", "demo"], &["demo#2385"]),
        (&["--repo", "none"], &[]),
        (&["--state", "DONE"], &["demo#2385", done]),
        (&["--state", "building"], &[building]),
        (&["--repo", "hgl-ai", "--state", "DONE"], &[done]),
        (&["--state", "BUILDING", "--repo", "demo"], &[]),
    ];
    for (options, wanted) in cases {
        let line = args(&[&["status"][..], options].concat());
        let shown = command::run(c.hub.as_ref(), &line).await.unwrap();
        let mut names: Vec<_> = shown.value["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| format!("{}#{}", t["repo"].as_str().unwrap(), t["issue"]))
            .collect();
        names.sort();
        assert_eq!(names, wanted, "{options:?}");
        for name in ["demo#2385", done, building] {
            let listed = shown.text.lines().any(|l| l.starts_with(name));
            assert_eq!(listed, wanted.contains(&name), "{options:?}: {name}");
        }
        // Only the tasks are filtered.
        for rest in ["hosts", "seats", "aside", "overrides"] {
            assert_eq!(shown.value[rest], all[rest], "{options:?}");
        }
    }
    let refused: [&[&str]; 11] = [
        &["--repo"],
        &["--state"],
        &["--other"],
        &["--other", "x"],
        &["--repo", "--state"],
        &["--repo", "demo#2385"],
        &["--repo", ""],
        &["--state", "LOST"],
        &["--repo", "demo", "--repo", "hgl-ai"],
        &["--state", "DONE", "--state", "DONE"],
        &["demo#2385", "--repo", "demo"],
    ];
    for options in refused {
        let line = args(&[&["status"][..], options].concat());
        let why = command::run(c.hub.as_ref(), &line).await.unwrap_err();
        assert_eq!(exit_code_for(&why), EXIT_USAGE, "{options:?}: {why}");
    }
}

#[tokio::test]
async fn status_of_a_task_starts_with_its_state_and_cost() {
    let (_, c) = context();
    let p = Projector::default();
    let line = args(&["status", "hgl-ai#2448"]);
    apply(&p, &c, example("evt.builder.progress.v1", "step-starts"), 1).await;
    let shown = command::run(c.hub.as_ref(), &line).await.unwrap();
    let first = shown.text.lines().next().unwrap();
    assert!(first.starts_with("hgl-ai#2448 BUILDING "), "{first}");
    assert!(!first.contains("cost"), "{first}");

    let mut cost = example("evt.usage.cost.v1", "two-workers-one-bound-again");
    apply(&p, &c, cost.clone(), 2).await;
    let shown = command::run(c.hub.as_ref(), &line).await.unwrap();
    let first = shown.text.lines().next().unwrap();
    let stated = " cost 5.31 USD, 222100 tokens in, 29200 out";
    assert!(first.ends_with(stated), "{first}");
    // The value is still the list of rows, and each has its line.
    let rows = get(&c, "timeline.hgl-ai.2448").await["rows"].clone();
    assert_eq!(shown.value, rows);
    let lines = shown.text.lines().count();
    assert_eq!(lines, rows.as_array().unwrap().len() + 1);

    cost["body"]["cost"] = json!({"input_tokens":222100,"output_tokens":29200});
    apply(&p, &c, cost, 3).await;
    let shown = command::run(c.hub.as_ref(), &line).await.unwrap();
    let first = shown.text.lines().next().unwrap();
    let stated = " cost 222100 tokens in, 29200 out";
    assert!(first.ends_with(stated), "{first}");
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

struct Expiry {
    bus: MemoryHub,
    clock: hgl_ai_kit::clock::ScriptedClock,
    c: Ctx,
    rules: hgl_ai_kit::hub::memory::MemoryClient,
    rev: hgl_ai_kit::Revision,
}

async fn expiry() -> Expiry {
    use hgl_ai_kit::Hub;
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let rules = bus.connect("rules");
    let rev = rules
        .doc_create("doc.rules.rules", json!({"timeline_kept":"5m"}))
        .await
        .unwrap();
    Expiry {
        bus,
        clock,
        c,
        rules,
        rev,
    }
}

#[tokio::test]
async fn expiry_uses_the_hub_clock() {
    let Expiry { c, clock, .. } = expiry().await;
    apply(
        &Projector::default(),
        &c,
        example("evt.forge.issue.v1", "closed"),
        1,
    )
    .await;
    let args = ["status".into(), "hgl-ai#2385".into()];
    let shown = command::run(c.hub.as_ref(), &args).await.unwrap();
    assert_eq!(shown.value.as_array().unwrap().len(), 1);
    clock.advance(chrono::Duration::minutes(5));
    let shown = command::run(c.hub.as_ref(), &args).await.unwrap();
    assert_eq!(shown.value["task"]["state"]["name"], "DONE");
    assert!(shown.value["timeline"].is_null());
    assert!(
        shown.text.starts_with("hgl-ai#2385 DONE "),
        "{}",
        shown.text
    );
    let why = "the rules keep it for 5m after a task ends (timeline_kept)";
    assert!(shown.text.contains(why), "{}", shown.text);
    let args = ["state".into(), "get".into(), "timeline.hgl-ai.2385".into()];
    let error = command::run(c.hub.as_ref(), &args).await.err().unwrap();
    assert!(error.to_string().contains(why), "{error}");
}

// hgl-ai#3665: without `timeline_kept` a timeline goes as its task ends.
#[tokio::test]
async fn status_answers_for_a_landed_task_when_the_rules_keep_no_timeline() {
    use hgl_ai_kit::Hub;
    let (bus, c) = context();
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();
    let p = Projector::default();
    let about = example("evt.roles.ready.v1", "ready")["env"]["about"].clone();
    let name = format!("{}#{}", about["repo"].as_str().unwrap(), about["issue"]);
    let args = ["status".into(), name.clone()];
    apply(&p, &c, example("evt.roles.ready.v1", "ready"), 1).await;
    let shown = command::run(c.hub.as_ref(), &args).await.unwrap();
    assert!(shown.value.is_array());
    let mut landed = example("evt.lander.landed.v1", "by-rules");
    landed["env"]["about"] = about;
    apply(&p, &c, landed, 2).await;
    let shown = command::run(c.hub.as_ref(), &args).await.unwrap();
    assert_eq!(shown.value["task"]["landed"]["place"], 2);
    assert!(
        shown.text.starts_with(&format!("{name} DONE "))
            && shown.text.contains("landed at EVT/2")
            && shown.text.contains("the rules set no time to keep it"),
        "{}",
        shown.text
    );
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
    resend["env"]["about"] = example("evt.roles.ready.v1", "ready")["env"]["about"].clone();
    resend["body"]["worker"] = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    apply(&p, &c, resend, 6).await;
    assert_eq!(get(&c, key).await["slot"]["seq"], 121186);
    apply(&p, &c, example("evt.bridge.turn.v2", "started"), 7).await;
    assert_eq!(get(&c, key).await["state"]["name"], "FIXING");
}

#[tokio::test]
async fn host_trees_keep_builder_tasks_and_idle_main() {
    use hgl_ai_kit::testing::schema::Schemas;
    let (_, c) = context();
    let mut host = example("evt.bridge.host.v1", "host");
    let trees = json!([
        {"kind":"task", "key":"host-a=demo=12", "task":{"repo":"demo","issue":12},
         "user":{"kind":"build","build":"20261219-090500-ab12cd"},
         "size_bytes":90, "build_bytes":45},
        {"kind":"main", "key":"host-a=demo", "repo":"demo",
         "size_bytes":42, "build_bytes":null},
        {"key":"host-a=demo=13", "task":{"repo":"demo","issue":13},
         "user":{"kind":"run","run":"20261219-090500-ab12ce"},
         "size_bytes":80, "build_bytes":40}
    ]);
    host["body"]["trees"] = trees.clone();
    apply(&Projector::default(), &c, host, 1).await;
    let doc = get(&c, "host.host-a").await;
    assert_eq!(doc["tree_inventory"], trees);
    let mut expected = trees;
    for i in [0, 2] {
        expected[i]["user"] = json!("builder");
        expected[i]["review"] = json!(false);
    }
    assert_eq!(doc["trees"], expected);
    let staged = staged::Staged::new(|name| name.ends_with(".schema.json"));
    let contracts = staged.contracts();
    let mut schemas = Schemas::new(std::slice::from_ref(&contracts));
    let errors = schemas.validate(&contracts.join("state/doc.state.host.v1.schema.json"), &doc);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn a_legacy_review_tree_keeps_its_seat_during_a_build() {
    let (_, c) = context();
    let mut host = example("evt.bridge.host.v1", "host");
    let legacy = json!({"seat":"seat-b", "task":{"repo":"demo","issue":7},
                        "review":true, "size_bytes":30, "build_bytes":null});
    host["body"]["trees"] = json!([legacy]);
    host["body"]["trees"][0]["user"] = json!({"kind":"build","build":"20261219-090500-ab12cd"});
    apply(&Projector::default(), &c, host, 1).await;
    assert_eq!(get(&c, "host.host-a").await["trees"], json!([legacy]));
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

fn host_examples() -> Vec<(&'static str, Value)> {
    let dir = "state/doc.state.host.v2.examples/ok/";
    let all = inputs::CONTRACTS.iter();
    all.filter_map(|(name, text)| {
        let name = name.strip_prefix(dir)?;
        Some((name, serde_json::from_str::<Value>(text).unwrap()))
    })
    .filter(|(_, doc)| doc["trees"].is_array())
    .collect()
}

#[tokio::test]
async fn host_v2_has_every_tree_of_the_last_heartbeat() {
    let (_, c) = context();
    let p = Projector::stating_hosts(HostVersion::V2);
    let mut other = example("evt.bridge.host.v1", "host");
    other["body"]["host"] = json!("host-b");
    other["body"]["trees"] = json!([{"kind":"main", "key":"host-b=demo", "repo":"demo",
        "size_bytes":42, "build_bytes":null}]);
    let kept = other["body"]["trees"].clone();
    apply(&p, &c, other, 1).await;
    // Each example is what the heartbeat with its trees gives. The first has an
    // idle task tree, and trees of a task's own kinds.
    let examples = host_examples();
    assert!(examples.len() > 1);
    let mut seq = 1;
    for (name, want) in examples {
        let mut host = example("evt.bridge.host.v1", "host");
        host["body"]["trees"] = want["trees"].clone();
        for tree in host["body"]["trees"].as_array_mut().unwrap() {
            tree["path"] = json!("work/private");
        }
        seq += 1;
        apply(&p, &c, host, seq).await;
        let doc = get(&c, "host.host-a").await;
        assert_eq!(doc["trees"], want["trees"], "{name}");
        assert!(!doc.to_string().contains("work/private"), "{name}");
    }
    apply(
        &p,
        &c,
        example("evt.bridge.host.v1", "probe-failed"),
        seq + 1,
    )
    .await;
    assert_eq!(get(&c, "host.host-a").await["trees"], json!([]));
    assert_eq!(get(&c, "host.host-b").await["trees"], kept);
}

#[tokio::test]
async fn host_v2_keeps_a_finished_turn_out_of_its_trees() {
    let (_, c) = context();
    let p = Projector::stating_hosts(HostVersion::V2);
    let host = example("evt.bridge.host.v1", "host");
    apply(&p, &c, host, 1).await;
    let before = get(&c, "host.host-a").await;
    apply(&p, &c, test_tree_turn("started"), 2).await;
    let doc = get(&c, "host.host-a").await;
    assert_eq!(inventory_seats(&doc).len(), 2);
    assert_eq!(doc["trees"], before["trees"]);
}

#[tokio::test]
async fn status_hosts_reads_both_versions() {
    for version in [HostVersion::V1, HostVersion::V2] {
        let (_, c) = context();
        let p = Projector::stating_hosts(version);
        apply(&p, &c, example("evt.bridge.host.v1", "host"), 1).await;
        let args = ["status".into(), "hosts".into()];
        let done = command::run(c.hub.as_ref(), &args).await.unwrap();
        assert_eq!(done.value["unreadable"], 0, "{version:?}");
        assert_eq!(done.value["hosts"][0]["host"], "host-a", "{version:?}");
    }
}

#[tokio::test]
async fn status_hosts_refuses_a_v2_tree_whose_key_names_another() {
    let good = example("doc.state.host.v2", "from-bridge-host");
    for (row, field, value) in [
        (0, "key", json!("host-b=demo=12")),
        (0, "task", json!({"repo":"demo","issue":13})),
        (1, "task", json!({"repo":"other","issue":40})),
        (3, "repo", json!("other")),
    ] {
        let (_, c) = context();
        let mut host = good.clone();
        host["trees"][row][field] = value;
        store(&c, "host.host-a", host).await;
        let args = ["status".into(), "hosts".into()];
        let done = command::run(c.hub.as_ref(), &args).await.unwrap();
        assert_eq!(done.value["unreadable"], 1, "{row} {field}");
        assert_eq!(done.value["hosts"], json!([]), "{row} {field}");
    }
}

#[tokio::test]
async fn a_rebuild_keeps_the_version_of_a_host() {
    for version in [HostVersion::V1, HostVersion::V2] {
        let (_, c) = context();
        let p = Projector::stating_hosts(version);
        apply(&p, &c, example("evt.bridge.host.v1", "host"), 1).await;
        let key = "doc.state.host.host-a";
        let good = c.hub.doc_get(key).await.unwrap().unwrap();
        let bad = json!({"corrupt":true});
        c.hub.doc_update(key, bad, good.revision).await.unwrap();
        let mut ask = example("override.state.v1", "rebuild");
        ask["body"]["item"]["id"] = json!(key);
        let ask = msg(ask, 2);
        let ov = serde_json::from_value(ask.body.clone()).unwrap();
        let done = p.way(&c, &ask, &ov).await;
        assert!(
            matches!(done, hgl_ai_kit::WayOutcome::Done(_)),
            "{version:?}"
        );
        assert_eq!(get(&c, "host.host-a").await, good.value, "{version:?}");
    }
}

fn test_tree_turn(phase: &str) -> Value {
    let mut turn = example("evt.bridge.turn.v2", phase);
    let env = turn["env"].as_object_mut().unwrap();
    env.remove("seat");
    env.remove("role");
    env["about"]["issue"] = json!(40);
    let b = &mut turn["body"];
    for part in ["seat", "target", "task"] {
        b[part]["issue"] = json!(40);
    }
    b["seat"]["role"] = json!("test");
    b["role"] = json!("test-writer");
    b["can_write"] = json!(false);
    if phase == "ended" {
        b["trigger"][0]["issue"] = json!(40);
    }
    turn
}

fn inventory_seats(host: &Value) -> Vec<(&str, &Value)> {
    let rows = host["tree_inventory"].as_array().unwrap();
    rows.iter()
        .filter(|row| !row["seat"].is_null())
        .map(|row| (row["key"].as_str().unwrap_or_default(), &row["seat"]))
        .collect()
}

#[tokio::test]
async fn a_test_tree_takes_its_seat_from_its_own_turn_in_either_order() {
    const KEY: &str = "host-a=demo=40=test";
    let seat = json!({"kind":"worker","role":"test","repo":"demo","issue":40});
    // The row beside it is a tree that v2 made, which states its own seat.
    let legacy = json!("seat-b");
    for turn_first in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut host = example("evt.bridge.host.v1", "host");
        let mut task_tree = host["body"]["trees"][0].clone();
        task_tree["key"] = json!("host-a=demo=40");
        task_tree["task"]["issue"] = json!(40);
        host["body"]["trees"]
            .as_array_mut()
            .unwrap()
            .push(task_tree);
        let turn = test_tree_turn("started");
        if turn_first {
            apply(&p, &c, turn, 1).await;
            assert!(get(&c, "host.host-a").await.get("tree_inventory").is_none());
            apply(&p, &c, host.clone(), 2).await;
        } else {
            apply(&p, &c, host.clone(), 1).await;
            let doc = get(&c, "host.host-a").await;
            assert_eq!(inventory_seats(&doc), [("", &legacy)]);
            apply(&p, &c, turn, 2).await;
        }
        let doc = get(&c, "host.host-a").await;
        assert_eq!(inventory_seats(&doc), [(KEY, &seat), ("", &legacy)]);
        // Each heartbeat keeps it, also after a restart.
        apply(&Projector::default(), &c, host.clone(), 3).await;
        let doc = get(&c, "host.host-a").await;
        assert_eq!(inventory_seats(&doc), [(KEY, &seat), ("", &legacy)]);
        let close = |phase, run, again| {
            let mut turn = close_turn(false, "landed", phase, run, again);
            turn["env"]["about"]["issue"] = json!(40);
            for part in ["seat", "target", "task"] {
                turn["body"][part]["issue"] = json!(40);
            }
            turn["body"]["seat"]["role"] = json!("test");
            turn["body"]["role"] = json!("test-writer");
            turn
        };
        apply(&p, &c, close("started", 1, false), 4).await;
        let doc = get(&c, "host.host-a").await;
        assert_eq!(inventory_seats(&doc), [(KEY, &seat), ("", &legacy)]);
        // The close removed the tree. Neither its end nor its run again
        // gives a seat to the tree that is made again under the same key.
        let gone = example("evt.bridge.host.v1", "probe-failed");
        apply(&p, &c, gone, 5).await;
        apply(&p, &c, close("ended", 1, false), 6).await;
        apply(&p, &c, close("started", 2, true), 7).await;
        apply(&p, &c, close("ended", 2, true), 8).await;
        apply(&p, &c, host, 9).await;
        let doc = get(&c, "host.host-a").await;
        assert_eq!(inventory_seats(&doc), [("", &legacy)]);
        // A turn of its own gives it one again.
        let mut turn = test_tree_turn("started");
        turn["body"]["id"] = json!("20261219T090000Z-host-a-test-demo-40-2-1");
        turn["body"]["note"]["seq"] = json!(115940);
        turn["body"]["notes"][0]["id"] = json!("work-again");
        turn["body"]["notes"][0]["seq"] = json!(115940);
        apply(&p, &c, turn, 10).await;
        let doc = get(&c, "host.host-a").await;
        assert_eq!(inventory_seats(&doc), [(KEY, &seat), ("", &legacy)]);
    }
}

#[tokio::test]
async fn a_test_turn_leaves_the_handoff_of_the_tasks_tree_alone() {
    let (_, c) = context();
    let p = Projector::default();
    let mut host = example("evt.bridge.host.v1", "host");
    host["body"]["trees"][4]["task"]["issue"] = json!(40);
    host["body"]["trees"][4]["seat"] = json!("seat-a");
    apply(&p, &c, host, 1).await;
    apply(&p, &c, test_tree_turn("ended"), 2).await;
    let task = get(&c, "task.demo.40").await;
    assert_eq!(task["trees"][0]["seat"], "seat-a");
    assert!(task["trees"][0].get("handoff").is_none());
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
    assert_eq!(old["withdrawn"], true);
}

#[tokio::test]
async fn state_get_reads_only_the_parts_a_thread_still_has() {
    let (_, c) = context();
    let p = Projector::default();
    let mut v = example("evt.forge.comment.v1", "created-with-text");
    v["body"]["body"] = json!("a".repeat(256 * 1024));
    for seq in 1..=3 {
        v["body"]["comment"] = json!(seq);
        apply(&p, &c, v.clone(), seq).await;
    }
    let read = async |key: &str| {
        let args = ["state", "get", key].map(String::from);
        command::run(c.hub.as_ref(), &args).await
    };
    let part = "thread.demo.17.2";
    let live = get(&c, part).await;
    assert!(read(part).await.is_ok());
    v["body"] = json!({"kind":"comment-deleted","number":17,"comment":3});
    apply(&p, &c, v, 4).await;
    let e = read(part).await.unwrap_err();
    assert_eq!(e.to_string(), "no such document");
    // A part an older projector left behind has no withdrawn mark.
    let key = "doc.state.thread.demo.17.2";
    let retired = c.hub.doc_get(key).await.unwrap().unwrap().revision;
    c.hub.doc_update(key, live, retired).await.unwrap();
    let e = read(part).await.unwrap_err();
    assert_eq!(e.to_string(), "no such part");
    assert!(read("thread.demo.17").await.is_ok());
}

#[tokio::test]
async fn an_item_larger_than_a_part_leaves_no_empty_part_before_it() {
    let (_, c) = context();
    let p = Projector::default();
    let mut v = example("evt.forge.comment.v1", "created-with-text");
    // Each control character takes six bytes once it is written as JSON.
    v["body"]["body"] = json!("\u{1}".repeat(256 * 1024));
    for seq in 1..=2 {
        v["body"]["comment"] = json!(seq);
        apply(&p, &c, v.clone(), seq).await;
    }
    let first = get(&c, "thread.demo.17").await;
    assert_eq!(first["parts"], 2);
    assert_eq!(first["comments"][0]["id"], 1);
    assert_eq!(get(&c, "thread.demo.17.2").await["comments"][0]["id"], 2);
}

#[tokio::test]
async fn late_push_can_lower_the_last_contributing_place_but_an_old_writer_cannot() {
    let (_, c) = context();
    let a = Projector::default();
    let b = Projector::default();
    let status = example("evt.lander.status.v1", "ready");
    let push = example("evt.forge.pr.v1", "synchronized");
    apply(&a, &c, example("evt.forge.pr.v1", "read"), 1).await;
    apply(&a, &c, status.clone(), 3).await;
    apply(&b, &c, push.clone(), 2).await;
    let key = "pr.hgl-ai.2410";
    let corrected = get(&c, key).await;
    assert_eq!(corrected["folded"]["place"], 2);
    assert_eq!(corrected["head"], push["env"]["about"]["head"]);
    let newer = msg(status.clone(), 4);
    assert_eq!(a.handle(&c, &newer).await, Handled::Done);
    assert_eq!(get(&c, key).await, corrected);
    apply(&Projector::default(), &c, status, 4).await;
    assert_eq!(get(&c, key).await, corrected);
}

#[tokio::test]
async fn pending_assignment_is_invisible_to_rebuild_and_skip_until_unskip() {
    let (bus, c) = context();
    let p = Projector::default();
    let task = "doc.state.task.hgl-ai.2399";
    let assign = example("evt.coordinator.decision.v2", "assign");
    bus.cut(task, 0);
    assert!(matches!(
        p.handle(&c, &msg(assign, 1)).await,
        Handled::Stuck(_)
    ));
    let mut r = example("override.state.v1", "rebuild");
    r["body"]["item"]["id"] = json!(task);
    let req = msg(r, 2);
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    assert!(matches!(
        p.way(&c, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Refused(_)
    ));
    let mut skip = example("override-record.v1", "skip-done");
    skip["body"]["item"]["id"] = json!("event-1");
    skip["body"]["aside"] = json!("event-1");
    apply(&p, &c, skip.clone(), 3).await;
    assert!(c.hub.doc_get(task).await.unwrap().is_none());
    assert_eq!(get(&c, "timeline.hgl-ai.2399").await["rows"], json!([]));
    assert_eq!(get(&c, "unit.state").await["aside"][0]["place"]["seq"], 1);
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 4).await;
    assert!(c.hub.doc_get(task).await.unwrap().is_none());
    assert!(matches!(
        p.way(&c, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Refused(_)
    ));
    skip["body"]["way"] = json!("unskip");
    skip["body"]["request"] = json!("retry-assignment");
    apply(&p, &c, skip, 5).await;
    assert_eq!(get(&c, "task.hgl-ai.2399").await["slot"]["seq"], 88010);
    assert_eq!(get(&c, "timeline.hgl-ai.2399").await["rows"][0]["place"], 1);
    assert!(get(&c, "unit.state").await.get("aside").is_none());
}

#[tokio::test]
async fn reader_checks_reject_contradictions_before_indexing_and_ignore_additions() {
    let (_, c) = context();
    let p = Projector::default();
    let mut landed = example("evt.lander.landed.v1", "by-rules");
    let mut no_pr = landed.clone();
    no_pr["env"]["about"].as_object_mut().unwrap().remove("pr");
    let mut merged = example("evt.forge.pr.v1", "merged");
    merged["env"]["about"]["head"] = json!("0".repeat(40));
    let mut issue = example("evt.forge.issue.v1", "opened-with-text");
    issue["env"]["about"]["pr"] = json!(17);
    let mut comment = example("evt.forge.comment.v1", "created-with-text");
    comment["env"]["about"]["pr"] = json!(23);
    let mut turn = example("evt.bridge.turn.v2", "started");
    turn["body"]["notes"] = json!([]);
    let mut host = example("evt.bridge.host.v1", "host");
    host["body"]["trees"][0]["key"] = json!("host-z=other=123");
    let mut binding = example("evt.bridge.seat.v1", "bound");
    binding["body"]["seat"]["issue"] = json!(100);
    let mut decision = example(
        "evt.coordinator.decision.v2",
        "v3-sendback-to-a-bound-worker",
    );
    decision["body"]["worker"]["issue"] = json!(1);
    for x in [no_pr, merged, issue, comment, turn, host, binding, decision] {
        assert!(
            matches!(p.handle(&c, &msg(x.clone(), 1)).await, Handled::Refused(_)),
            "{}",
            x["env"]["kind"]
        );
    }
    assert!(c.hub.doc_keys("doc.state.").await.unwrap().is_empty());
    landed["body"]["task"] = json!({"repo":"demo","issue":12});
    apply(&p, &c, landed, 1).await;
    assert_eq!(get(&c, "task.hgl-ai.1007").await["state"]["name"], "DONE");
    assert!(
        c.hub
            .doc_get("doc.state.task.demo.12")
            .await
            .unwrap()
            .is_none()
    );
    let mut up = example("up.v1", "no-host");
    up["env"]["kind"] = json!("evt.forge.up");
    up["env"]["sender"] = json!("forge");
    up["env"]["about"] = json!({"repo":"demo","issue":12});
    up["body"]["kind"] = json!("comment-deleted");
    apply(&p, &c, up.clone(), 2).await;
    apply(&Projector::default(), &c, up, 2).await;
    assert!(
        c.hub
            .doc_get("doc.state.thread.demo.12")
            .await
            .unwrap()
            .is_none()
    );
}

/// The coordinator's decision on a failure of main has a repository and a head, and no task.
#[tokio::test]
async fn a_failure_of_main_is_taken_and_changes_no_task() {
    let failures = [
        "main-failure-tests",
        "main-failure-build",
        "main-failure-test-in-failing-step",
    ]
    .map(|name| example("evt.coordinator.decision.v2", name));
    let (_, empty) = context();
    let (_, c) = context();
    let p = Projector::default();
    // A task whose pull request is at the head that failed is not the failure's either.
    // The third failure is of another head than the first two.
    let head = |n: usize| failures[n]["env"]["about"]["head"].as_str().unwrap();
    assert_eq!(head(0), head(1));
    assert_ne!(head(0), head(2));
    for (issue, number, head, seq) in [(17, 18, head(0), 1), (12, 40, head(2), 3)] {
        let mut ready = ready_for(issue, head);
        ready["env"]["about"]["pr"] = json!(number);
        let mut read = forge_pr_at("read", head);
        read["env"]["about"]["pr"] = json!(number);
        apply(&p, &c, ready, seq).await;
        apply(&p, &c, read, seq + 1).await;
        let task = json!({"repo":"demo","issue":issue});
        let pr = get(&c, &format!("pr.demo.{number}")).await;
        assert_eq!((&pr["task"], &pr["head"]), (&task, &json!(head)));
        let pr = &get(&c, &format!("task.demo.{issue}")).await["pr"];
        assert_eq!((&pr["number"], &pr["head"]), (&json!(number), &json!(head)));
    }
    let before = picture(&c).await;

    let alone = Projector::default();
    for (seq, failure) in (5..).zip(&failures) {
        // Under its own id, which is longer than others.
        let wire = serde_json::to_vec(failure).unwrap();
        let m = Message::decode(&wire, Place::new("EVT", seq)).unwrap();
        let id = &m.env.id;
        assert_eq!(p.handle(&c, &m).await, Handled::Done, "{id}");
        assert_eq!(picture(&c).await, before, "{id}");
        assert_eq!(alone.handle(&empty, &m).await, Handled::Done, "{id}");
        assert_eq!(picture(&empty).await, BTreeMap::new(), "{id}");
    }
}

fn decision(kind: &str, seq: u64) -> Value {
    let mut v = example("evt.coordinator.decision.v2", "assign");
    v["env"]["about"] = json!({"repo":"demo","issue":12});
    v["body"]["to"] = json!("seat-a");
    v["body"]["action"] = json!(kind);
    v["body"]["note"]["id"] = json!(format!("note-{seq}"));
    v["body"]["note"]["seq"] = json!(seq);
    v
}
#[tokio::test]
async fn admitted_close_and_end_cannot_remove_a_later_slot() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, decision("closed", 88010), 1).await;
    apply(&p, &c, decision("assign", 88011), 2).await;
    for (phase, place) in [("started", 3), ("ended", 4)] {
        let mut v = example("evt.bridge.turn.v2", phase);
        v["body"]["notes"][0]["seq"] = json!(88010);
        v["body"]["notes"][0]["kind"] = json!("closed");
        v["body"]["notes"][0]["id"] = json!("note-88010");
        let field = if phase == "started" {
            &mut v["body"]["note"]
        } else {
            &mut v["body"]["trigger"][0]
        };
        field["kind"] = json!("closed");
        field["seq"] = json!(88010);
        apply(&p, &c, v, place).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["slot"]["seq"], 88011);
        assert_ne!(task["state"]["name"], "DONE");
    }
}

#[tokio::test]
async fn original_note_time_wins_and_a_worker_is_never_inferred_to_be_coordinator() {
    for reverse in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut d = decision("assign", 115923);
        d["body"]["note"]["id"] = json!("note-0007-7c1e");
        let mut events = [d.clone(), example("evt.bridge.turn.v2", "started")];
        if reverse {
            events.reverse();
        }
        for (i, v) in events.into_iter().enumerate() {
            apply(&p, &c, v, i as u64 + 1).await;
        }
        apply(&p, &c, example("evt.bridge.turn.v2", "ended"), 3).await;
        assert_eq!(
            get(&c, "task.demo.12").await["last"]["at"],
            d["body"]["note"]["time"]
        );
    }
    let (_, c) = context();
    let mut v = example("evt.bridge.turn.v2", "ended-notes-from-a-worker");
    v["body"]["trigger"][0]["to"] = json!("seat-a");
    apply(&Projector::default(), &c, v, 1).await;
    assert!(get(&c, "task.demo.12").await.get("last").is_none());
}

fn ready(pr: u64, head: &str) -> Value {
    let mut v = example("evt.roles.ready.v1", "ready");
    v["body"]["ready_authors"]["task"]["issue"] = json!(17);
    v["env"]["about"] = json!({"repo":"demo","pr":pr,"issue":17,"head":head});
    v
}

#[tokio::test]
async fn push_invalidates_landing_and_old_ready_but_preserves_old_reviews() {
    let (_, c) = context();
    let p = Projector::default();
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    apply(&p, &c, ready(18, &a), 1).await;
    let mut landing = example("evt.lander.status.v1", "ready");
    landing["env"]["about"] = json!({"repo":"demo","pr":18,"head":a});
    landing["body"]["repo"] = json!("demo");
    landing["body"]["pr"] = json!(18);
    landing["body"]["head"] = json!(a);
    apply(&p, &c, landing, 2).await;
    let key = "task.demo.17";
    assert_eq!(get(&c, key).await["state"]["name"], "LANDING");
    let mut push = example("evt.forge.pr.v1", "synchronized");
    push["env"]["about"] = json!({"repo":"demo","pr":18,"head":b});
    apply(&p, &c, push, 3).await;
    apply(&p, &c, ready(18, &a), 4).await;
    let review = example("evt.forge.review.v1", "changes-with-text");
    apply(&p, &c, review.clone(), 5).await;
    let task = get(&c, key).await;
    assert_eq!(task["state"]["name"], "QUEUED");
    assert_eq!(task["pr"]["head"], b);
    assert_eq!(get(&c, "pr.demo.18").await["folded"]["place"], 3);
    assert_eq!(get(&c, "thread.demo.17").await["reviews"][0]["head"], a);
    assert_eq!(get(&c, "timeline.demo.17").await["rows"][4]["place"], 5);
    let first = picture(&c).await;
    apply(&Projector::default(), &c, review, 5).await;
    assert_eq!(picture(&c).await, first);
}

#[tokio::test]
async fn closed_pr_and_late_comments_cannot_displace_the_open_link() {
    let (_, c) = context();
    let p = Projector::default();
    let a = "a".repeat(40);
    apply(&p, &c, ready(18, &a), 1).await;
    apply(&p, &c, ready(19, &a), 2).await;
    let mut close = example("evt.forge.pr.v1", "read");
    close["env"]["about"] = json!({"repo":"demo","pr":18,"head":a});
    close["body"] = json!({"kind":"pull-request-closed","closed_at":"2026-12-19T10:00:00Z"});
    apply(&p, &c, close.clone(), 3).await;
    let mut comment = example("evt.forge.comment.v1", "created-with-text");
    comment["env"]["about"] = json!({"repo":"demo","pr":18});
    comment["body"]["number"] = json!(18);
    apply(&p, &c, comment, 4).await;
    assert_eq!(get(&c, "task.demo.17").await["pr"]["number"], 19);
    close["env"]["about"]["pr"] = json!(19);
    apply(&p, &c, close, 5).await;
    assert!(get(&c, "task.demo.17").await.get("pr").is_none());
}

async fn apply_owed(p: &Projector, c: &Ctx) {
    // The done event refers to this exact end by its envelope id.
    let end = example("evt.bridge.turn.v2", "failed-round-end-owed");
    let m = Message::decode(&serde_json::to_vec(&end).unwrap(), Place::new("EVT", 1)).unwrap();
    assert_eq!(p.handle(c, &m).await, Handled::Done);
}

#[tokio::test]
async fn specific_waits_survive_unrelated_activity_until_their_matching_end() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    apply_owed(&p, &c).await;
    apply(&p, &c, readied("demo", 12), 2).await;
    let mut note = example("evt.bridge.note.v1", "taken");
    apply(&p, &c, note.clone(), 3).await;
    assert_eq!(get(&c, key).await["state"]["for"], "push");
    let mut done = example("evt.bridge.turn.v2", "round-end-done");
    let id = done["body"]["id"].clone();
    done["body"]["id"] = json!("20261219T090000Z-host-a-impl-demo-12-1-9");
    apply(&p, &c, done.clone(), 4).await;
    assert_eq!(get(&c, key).await["state"]["for"], "push");
    done["body"]["id"] = id;
    let mut unrelated = done.clone();
    unrelated["body"]["from_turn"] = json!("wrong-end");
    apply(&p, &c, unrelated, 5).await;
    assert_eq!(get(&c, key).await["state"]["for"], "push");
    apply(&p, &c, done, 6).await;
    assert_eq!(get(&c, key).await["state"]["for"], "review");
    note["body"]["state"] = json!("ended");
    note["body"]["end"] = json!("drop");
    note["body"]["reason"] = json!("cleared");
    apply(&p, &c, note, 7).await;
    assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
    let mut test = example("evt.tester.not_run.v1", "no-tester");
    test["env"]["about"]["issue"] = json!(12);
    apply(&p, &c, test.clone(), 8).await;
    let mut build = example("evt.builder.built.v1", "gate-pass-fresh");
    build["env"]["about"] = test["env"]["about"].clone();
    build["body"]["replaces"] = json!("20261127-083000-aaaaaa");
    apply(&p, &c, build, 9).await;
    assert_eq!(get(&c, "task.hgl-ai.12").await["state"]["for"], "test");
}

fn park() -> Value {
    let mut v = example("evt.coordinator.decision.v2", "escalate");
    v["env"]["about"] = json!({"repo":"demo","issue":12});
    v["body"]["action"] = json!("park");
    v["body"]["reason"] = json!("waiting for a dependency");
    v
}

/// A Ready of a task that has no pull request yet.
fn readied(repo: &str, issue: u64) -> Value {
    let mut v = example("evt.roles.ready.v1", "ready");
    v["body"]["ready_authors"]["task"] = json!({"repo":repo,"issue":issue});
    v["env"]["about"] = json!({"repo":repo,"issue":issue});
    v
}

fn worker_turn(kind: &str, from: &str) -> [Value; 3] {
    let mut taken = example("evt.bridge.note.v1", "taken");
    let mut start = example("evt.bridge.turn.v2", "started");
    let mut end = example("evt.bridge.turn.v2", "ended");
    if kind == "review" {
        for turn in [&mut start, &mut end] {
            turn["body"]["seat"]["role"] = json!("review");
            turn["body"]["role"] = json!("reviewer");
            turn["body"]["target"]["review"] = json!(true);
            turn["body"]["can_write"] = json!(false);
        }
        start["env"]["role"] = json!("reviewer");
    }
    taken["body"]["note"] = start["body"]["notes"][0]["id"].clone();
    taken["body"]["seat"] = start["body"]["seat"].clone();
    taken["body"]["kind"] = json!(format!("note.{kind}"));
    taken["body"]["sender"] = json!(from);
    for note in [&mut start["body"]["notes"][0], &mut end["body"]["notes"][0]] {
        note["kind"] = json!(kind);
        note["from"] = json!(from);
    }
    start["body"]["note"]["kind"] = json!(kind);
    start["body"]["note"]["from"] = json!(from);
    end["body"]["trigger"][0]["kind"] = json!(kind);
    end["body"]["trigger"][0]["from"] = json!(from);
    [taken, start, end]
}

#[tokio::test]
async fn owner_wait_ends_only_on_recovery_for_this_task() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    let mut blocked = example("evt.roles.blocked.v1", "blocked");
    let mut answer = example("evt.owner.answer.v1", "accept");
    blocked["env"]["about"]["ask"] = answer["body"]["id"].clone();
    apply(&p, &c, blocked.clone(), 1).await;
    let mut other = answer.clone();
    other["env"]["about"] = json!({"repo":"demo","issue":12});
    other["body"]["id"] = json!("q-1234abcd");
    apply(&p, &c, other, 2).await;
    assert_eq!(get(&c, key).await["state"]["for"], "owner");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    apply(&p, &c, answer, 3).await;
    let task = get(&c, key).await;
    assert_eq!(task["state"]["name"], "QUEUED");
    assert!(task.get("waits").is_none());

    blocked["env"]["about"]["ask"] = json!("q-1234abce");
    apply(&p, &c, blocked, 4).await;
    assert_eq!(get(&c, key).await["state"]["for"], "owner");
    let mut sendback = decision("sendback", 115923);
    let [_, start, end] = worker_turn("sendback", "coordinator");
    sendback["body"]["note"]["id"] = start["body"]["notes"][0]["id"].clone();
    apply(&p, &c, sendback, 5).await;
    assert_eq!(get(&c, key).await["state"]["for"], "turn");
    apply(&p, &c, start, 6).await;
    assert_eq!(get(&c, key).await["state"]["name"], "FIXING");
    apply(&p, &c, example("evt.roles.ready.v1", "ready"), 7).await;
    apply(&p, &c, end, 8).await;
    assert_eq!(get(&c, key).await["state"]["for"], "review");
}

fn owner_override(way: &str, item: &str, outcome: &str) -> Value {
    let mut v = example("override-record.v1", "merge-done");
    v["env"]["kind"] = json!("evt.owner.override");
    v["env"]["sender"] = json!("owner");
    v["body"] = json!({"request":"r-1","by":"operator","way":way,"item":{"id":item},
        "reason":"asked again","outcome":outcome});
    if outcome == "refused" {
        v["body"]["refusal"] = json!("it is closed");
    }
    v
}

/// The answer to q-0123abcd, which the envelope places at this issue of demo or at none.
fn answer_about(issue: Option<u64>) -> Value {
    let mut v = example("evt.owner.answer.v1", "accept");
    v["env"].as_object_mut().unwrap().remove("about");
    if let Some(issue) = issue {
        v["env"]["about"] = json!({"repo":"demo","issue":issue});
    }
    v
}

/// The coordinator's word that the owner unit has this thread, which demo's `issue`
/// waits for, as withdrawn.
fn thread_over(thread: &str, issue: u64) -> Value {
    let mut v = example("evt.coordinator.decision.v2", "not-acted");
    v["env"]["id"] = json!(format!(
        "wait-thread-over-{thread}-0123456789abcdef-{issue:016x}"
    ));
    v["env"]["about"] = json!({"repo":"demo","issue":issue});
    v["body"] = json!({"trigger":0,"rule":"wait-thread-over","action":"again",
        "state":"not-acted","to":null,"candidates":[],
        "reason":format!("{thread}, which the task waits for, is withdrawn")});
    v
}

/// The record of a close names no task, only the question.
#[tokio::test]
async fn owner_wait_ends_when_the_operator_closes_its_question() {
    let (_, c) = context();
    let p = Projector::default();
    let mut blocked = example("evt.roles.blocked.v1", "blocked");
    blocked["env"]["about"]["ask"] = json!("q-0123abcd");
    apply(&p, &c, blocked, 1).await;
    let others = [
        owner_override("close", "q-1234abcd", "done"),
        owner_override("close", "q-0123abcd", "refused"),
        owner_override("skip", "q-0123abcd", "done"),
    ];
    for (i, other) in others.into_iter().enumerate() {
        apply(&p, &c, other, i as u64 + 2).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
    }
    let close = owner_override("close", "q-0123abcd", "done");
    // The same from a warm fold and from a replay.
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, close.clone(), 5).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["state"]["name"], "QUEUED");
        assert!(task.get("waits").is_none());
    }
    let history = get(&c, "timeline.demo.12").await;
    let last = history["rows"].as_array().unwrap().last().unwrap();
    assert_eq!(last["kind"], "evt.owner.override");
    assert_eq!(last["change"]["to"], "QUEUED");
}

#[tokio::test]
async fn owner_wait_does_not_start_on_a_question_that_is_over() {
    let close = owner_override("close", "q-0123abcd", "done");
    for (by_turn_end, over) in [false, true]
        .into_iter()
        .flat_map(|by| [(by, close.clone()), (by, answer_about(Some(99)))])
    {
        for (ask, waits) in [("q-0123abcd", false), ("q-1234abcd", true)] {
            let (_, c) = context();
            let p = Projector::default();
            let [taken, start, mut end] = worker_turn("assign", "coordinator");
            let mut blocked = example("evt.roles.blocked.v1", "blocked");
            blocked["env"]["about"]["ask"] = json!(ask);
            end["body"]["outcome"] = json!("blocked");
            end["env"]["about"]["ask"] = json!(ask);
            let mut events = vec![taken, start, over.clone()];
            if !by_turn_end {
                events.push(blocked);
            }
            let last = events.len() as u64 + 1;
            for (i, event) in events.into_iter().enumerate() {
                apply(&p, &c, event, i as u64 + 1).await;
            }
            // The same from a warm fold and from a replay.
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, end.clone(), last).await;
                let task = get(&c, "task.demo.12").await;
                if waits {
                    assert_eq!(task["state"]["for"], "owner");
                } else {
                    assert_eq!(task["state"]["name"], "QUEUED");
                    assert!(task.get("waits").is_none());
                }
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_outlives_a_later_block_on_a_closed_question() {
    let mut open = example("evt.roles.blocked.v1", "blocked");
    open["env"]["about"]["ask"] = json!("q-1234abcd");
    for (earlier, detail) in [(park(), "waiting for a dependency"), (open, "blocked")] {
        for by_turn_end in [false, true] {
            let (_, c) = context();
            let p = Projector::default();
            let [taken, start, mut end] = worker_turn("assign", "coordinator");
            let mut blocked = example("evt.roles.blocked.v1", "blocked");
            blocked["env"]["about"]["ask"] = json!("q-0123abcd");
            end["body"]["outcome"] = json!("blocked");
            end["env"]["about"]["ask"] = json!("q-0123abcd");
            let close = owner_override("close", "q-0123abcd", "done");
            let mut events = vec![taken, start, close, earlier.clone()];
            if !by_turn_end {
                events.push(blocked);
            }
            let last = events.len() as u64 + 1;
            for (i, event) in events.into_iter().enumerate() {
                apply(&p, &c, event, i as u64 + 1).await;
            }
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, end.clone(), last).await;
                let task = get(&c, "task.demo.12").await;
                assert_eq!(task["state"]["for"], "owner");
                assert_eq!(task["state"]["detail"], detail);
            }
        }
    }
}

/// A writer's turn whose commit was refused, and the role's word on it.
fn refused_turn() -> [Value; 4] {
    let [taken, start, mut end] = worker_turn("assign", "coordinator");
    let mut refused = example("evt.roles.blocked.v1", "commit-refused");
    refused["body"]["commit_refused"]["turn"] = start["body"]["id"].clone();
    end["body"]["id"] = start["body"]["id"].clone();
    end["body"]["outcome"] = json!("blocked");
    end["body"]["forge_has"] = json!(false);
    end["body"].as_object_mut().unwrap().remove("end_head");
    [taken, start, refused, end]
}

fn assert_waits(task: &Value, on: &str, detail: &str) {
    let state = &task["state"];
    assert_eq!(state["name"], "WAITING", "{state}");
    assert_eq!(state["for"], on, "{state}");
    let shown = state["detail"].as_str().unwrap_or_default();
    assert!(shown.contains(detail), "{state}");
}

/// hgl-ai#4243: hgl-ai#3645 and hgl-ai#3767 stood at a push that could not come.
#[tokio::test]
async fn a_refused_commit_waits_for_a_change_and_never_for_a_push() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    let [taken, start, refused, end] = refused_turn();
    // The bridge states no `forge_has` for a round end that ran alone.
    let mut alone = example("evt.bridge.turn.v2", "no-model-round-end-alone");
    alone["body"]["outcome"] = json!("blocked");
    let mut owing = alone.clone();
    owing["body"]["forge_has"] = json!(false);
    // The coordinator tells the controller of each block of a worker.
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(3);
    apply(&p, &c, taken, 1).await;
    apply(&p, &c, start, 2).await;
    apply(&p, &c, refused, 3).await;
    assert_eq!(get(&c, key).await["state"]["name"], "CODING");
    for (at, event) in [(4, end), (5, escalate), (6, alone), (7, owing)] {
        // The same from a warm fold and from a replay.
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, event.clone(), at).await;
            let task = get(&c, key).await;
            assert_waits(&task, "change", "home-path at src/report.rs:84");
            assert_waits(&task, "change", "leftover-file at src/report.rs.orig");
        }
    }
    let mut again = park();
    again["body"]["rule"] = json!("commit-refused");
    again["body"]["for"] = json!("change");
    let reason = "commit refused again: home-path at src/report.rs:84";
    again["body"]["reason"] = json!(reason);
    apply(&p, &c, again, 8).await;
    assert_waits(&get(&c, key).await, "change", reason);
}

#[tokio::test]
async fn a_refused_commit_is_shown_also_when_its_turn_ended_first() {
    for outcome in ["blocked", "failed"] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, start, mut refused, mut end] = refused_turn();
        // The role leaves none out before it has listed ten.
        let hit = refused["body"]["commit_refused"]["at"][0].clone();
        refused["body"]["commit_refused"]["at"] = json!(vec![hit; 10]);
        refused["body"]["commit_refused"]["omitted"] = json!(3);
        end["body"]["outcome"] = json!(outcome);
        if outcome == "failed" {
            end["body"]["phase"] = json!("failed");
            end["body"]["ending"] = json!({"kind":"crashed","why":"the run broke"});
        }
        for (i, event) in [taken, start, end].into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "change");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, refused.clone(), 4).await;
            let task = get(&c, "task.demo.12").await;
            let shown = "commit refused at 13 places: home-path at src/report.rs:84";
            assert_waits(&task, "change", shown);
        }
    }
}

#[tokio::test]
async fn a_refused_commit_ends_its_wait_when_its_round_end_is_done() {
    for told in [true, false] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, start, refused, end] = refused_turn();
        let mut done = example("evt.bridge.turn.v2", "round-end-done");
        let other = done.clone();
        done["body"]["id"] = end["body"]["id"].clone();
        done["body"]["from_turn"] = json!("event-4");
        apply(&p, &c, taken, 1).await;
        apply(&p, &c, start, 2).await;
        if told {
            apply(&p, &c, refused, 3).await;
        }
        apply(&p, &c, end, 4).await;
        apply(&p, &c, other, 5).await;
        assert_waits(&get(&c, "task.demo.12").await, "change", "commit refused");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, done.clone(), 6).await;
            let task = get(&c, "task.demo.12").await;
            assert_eq!(task["state"]["name"], "QUEUED");
            assert!(task.get("waits").is_none());
        }
    }
}

/// Another Git process held up the commit: there is no head to push yet.
#[tokio::test]
async fn a_commit_that_was_put_off_waits_with_its_reason() {
    let why = "no commit: another git process holds the checkout";
    for (outcome, error, detail) in [
        ("busy", Some(why), why),
        ("busy", None, "work not committed"),
        ("failed", None, why),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, start, _, mut end] = refused_turn();
        end["body"]["outcome"] = json!(outcome);
        if outcome == "failed" {
            end["body"]["phase"] = json!("failed");
            end["body"]["ending"] = json!({"kind":"crashed","why":why});
        }
        if let Some(error) = error {
            end["body"]["error"] = json!(error);
        }
        let mut done = example("evt.bridge.turn.v2", "round-end-done");
        done["body"]["id"] = end["body"]["id"].clone();
        done["body"]["from_turn"] = json!("event-3");
        for (i, event) in [taken, start, end].into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert_waits(&get(&c, "task.demo.12").await, "change", detail);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, done.clone(), 4).await;
            assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "QUEUED");
        }
    }
}

/// The bridge runs that round end alone, and no commit was tried before.
#[tokio::test]
async fn a_turn_cut_short_by_a_restart_waits_for_its_push() {
    let (_, c) = context();
    let end = example("evt.bridge.turn.v2", "failed-restart");
    apply(&Projector::default(), &c, end, 1).await;
    assert_waits(&get(&c, "task.demo.17").await, "push", "round end");
}

/// The next writer's turn, which gets no further than the round end that `debt` owes.
fn next_refused_turn(debt: &str, at: &str) -> [Value; 3] {
    let [mut taken, mut start, mut end] = worker_turn("assign", "coordinator");
    taken["body"]["note"] = json!("note-0008-7c1e");
    for turn in [&mut start, &mut end] {
        turn["body"]["id"] = json!(format!("{at}-host-a-impl-demo-1-2"));
        turn["body"]["started_at"] = json!(at);
        turn["body"]["from_turn"] = json!(debt);
        turn["body"]["notes"][0]["id"] = json!("note-0008-7c1e");
        turn["body"]["notes"][0]["seq"] = json!(115930);
    }
    start["body"]["note"]["seq"] = json!(115930);
    end["body"]["trigger"][0]["seq"] = json!(115930);
    end["body"]["ended_at"] = json!(at);
    end["body"]["outcome"] = json!("blocked");
    end["body"]["error"] = json!("no commit: hygiene: home-path at src/report.rs:84");
    for field in ["end_head", "forge_has"] {
        end["body"].as_object_mut().unwrap().remove(field);
    }
    [taken, start, end]
}

/// The role sends no second event where the next writer meets the same refusal.
#[tokio::test]
async fn a_refusal_that_the_next_turn_meets_again_keeps_its_reason() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    let first = refused_turn();
    let mut done = example("evt.bridge.turn.v2", "round-end-done");
    done["body"]["id"] = first[3]["body"]["id"].clone();
    done["body"]["from_turn"] = json!("event-4");
    let [taken, start, end] = next_refused_turn("event-4", "20261219T091000Z");
    let events = first.into_iter().chain([taken, start]);
    for (i, event) in events.enumerate() {
        apply(&p, &c, event, i as u64 + 1).await;
    }
    assert_eq!(get(&c, key).await["state"]["name"], "CODING");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, end.clone(), 7).await;
        let task = get(&c, key).await;
        assert_waits(&task, "change", "home-path at src/report.rs:84");
    }
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, done.clone(), 8).await;
        assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
    }
}

/// The same event for the task of the example `failed-restart`.
fn of_the_cut_task(mut event: Value) -> Value {
    event["env"]["about"]["issue"] = json!(17);
    for part in ["seat", "target", "task"] {
        if event["body"][part].is_object() {
            event["body"][part]["issue"] = json!(17);
        }
    }
    let triggers = event["body"].get_mut("trigger");
    for trigger in triggers.and_then(Value::as_array_mut).into_iter().flatten() {
        trigger["issue"] = json!(17);
    }
    event
}

/// The bridge's run of the round end that the cut turn owes, by its end at place 1.
fn alone_after_restart() -> Value {
    let mut alone = of_the_cut_task(example("evt.bridge.turn.v2", "no-model-round-end-alone"));
    alone["body"]["id"] = json!("20261219T123701Z-host-a-impl-demo-17-1-2");
    alone["body"]["started_at"] = json!("20261219T123701Z");
    alone["body"]["ended_at"] = json!("20261219T123702Z");
    alone["body"]["from_turn"] = json!("event-1");
    alone
}

fn cut_round_end_done(cut: &Value) -> Value {
    let mut done = of_the_cut_task(example("evt.bridge.turn.v2", "round-end-done"));
    done["body"]["id"] = cut["body"]["id"].clone();
    done["body"]["from_turn"] = json!("event-1");
    done
}

/// The turn that the restart cut short said nothing of a refusal.
#[tokio::test]
async fn a_refusal_after_a_restart_is_never_shown_as_a_push() {
    let key = "task.demo.17";
    let detail = "home-path at src/report.rs:84";
    for ran_alone in [true, false] {
        for told in [true, false] {
            let (_, c) = context();
            let p = Projector::default();
            let cut = example("evt.bridge.turn.v2", "failed-restart");
            let done = cut_round_end_done(&cut);
            apply(&p, &c, cut, 1).await;
            assert_waits(&get(&c, key).await, "push", "round end");
            if ran_alone {
                let mut alone = alone_after_restart();
                alone["body"]["outcome"] = json!("blocked");
                alone["body"]["error"] = json!(format!("no commit: hygiene: {detail}"));
                for handler in [&p, &Projector::default()] {
                    apply(handler, &c, alone.clone(), 2).await;
                    assert_waits(&get(&c, key).await, "change", detail);
                }
            }
            let next = next_refused_turn("event-1", "20261219T124000Z");
            let [taken, start, end] = next.map(of_the_cut_task);
            let mut refused = of_the_cut_task(example("evt.roles.blocked.v1", "commit-refused"));
            refused["body"]["commit_refused"]["turn"] = start["body"]["id"].clone();
            apply(&p, &c, taken, 3).await;
            apply(&p, &c, start, 4).await;
            if told {
                apply(&p, &c, refused, 5).await;
            }
            assert_eq!(get(&c, key).await["state"]["name"], "CODING");
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, end.clone(), 6).await;
                assert_waits(&get(&c, key).await, "change", detail);
            }
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, done.clone(), 7).await;
                assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn a_round_end_that_fails_after_a_restart_gives_its_reason() {
    let key = "task.demo.17";
    let why = "the work is in the checkout and not committed";
    for (ending, on, detail) in [
        (json!({"kind":"crashed","why":why}), "change", why),
        // The bridge runs that one again.
        (json!({"kind":"restart"}), "push", "round end"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let cut = example("evt.bridge.turn.v2", "failed-restart");
        let done = cut_round_end_done(&cut);
        let mut alone = alone_after_restart();
        alone["body"]["phase"] = json!("failed");
        alone["body"]["outcome"] = json!("failed");
        alone["body"]["ending"] = ending;
        apply(&p, &c, cut, 1).await;
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, alone.clone(), 2).await;
            assert_waits(&get(&c, key).await, on, detail);
        }
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, done.clone(), 3).await;
            assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
        }
    }
}

/// The model can report a block in the turn whose commit is then refused.
#[tokio::test]
async fn a_refused_commit_is_shown_again_after_the_owners_answer() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    let [taken, start, refused, end] = refused_turn();
    let mut answer = example("evt.owner.answer.v1", "accept");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    let mut blocked = example("evt.roles.blocked.v1", "blocked");
    blocked["env"]["about"]["ask"] = answer["body"]["id"].clone();
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(3);
    let mut second = escalate.clone();
    second["body"]["trigger"] = json!(4);
    let events = [taken, start, blocked, refused, end, escalate, second];
    for (i, event) in events.into_iter().enumerate() {
        apply(&p, &c, event, i as u64 + 1).await;
        if i >= 4 {
            assert_eq!(get(&c, key).await["state"]["for"], "owner");
        }
    }
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, answer.clone(), 8).await;
        let task = get(&c, key).await;
        assert_waits(&task, "change", "home-path at src/report.rs:84");
    }
}

/// The coordinator escalates each block of a worker, and its decision names no question.
#[tokio::test]
async fn owner_wait_of_an_escalated_block_ends_with_its_question() {
    let mut blocked = example("evt.roles.blocked.v1", "blocked");
    blocked["env"]["about"]["ask"] = json!("q-0123abcd");
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(1);
    let mut unrelated = escalate.clone();
    unrelated["body"]["trigger"] = json!(88001);
    let close = owner_override("close", "q-0123abcd", "done");
    let mut answer = example("evt.owner.answer.v1", "accept");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    for (second, third, waits) in [
        (&escalate, &close, false),
        (&close, &escalate, false),
        (&escalate, &answer, false),
        (&unrelated, &close, true),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, blocked.clone(), 1).await;
        apply(&p, &c, second.clone(), 2).await;
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, third.clone(), 3).await;
            let task = get(&c, "task.demo.12").await;
            if waits {
                assert_eq!(task["state"]["for"], "owner");
            } else {
                assert_eq!(task["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_keeps_the_blocked_question_through_turn_end() {
    for replacement in [None, Some("question"), Some("park")] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, start, mut end] = worker_turn("assign", "coordinator");
        let mut blocked = example("evt.roles.blocked.v1", "blocked");
        let mut answer = example("evt.owner.answer.v1", "accept");
        answer["env"]["about"] = json!({"repo":"demo","issue":12});
        blocked["env"]["about"]["ask"] = answer["body"]["id"].clone();
        end["body"]["outcome"] = json!("blocked");
        for (i, event) in [taken, start, blocked].into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        if replacement == Some("park") {
            apply(&p, &c, park(), 4).await;
        } else if replacement == Some("question") {
            end["env"]["about"]["ask"] = json!("q-1234abcd");
        }
        apply(&p, &c, end, 5).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, answer.clone(), 6).await;
            let task = get(&c, "task.demo.12").await;
            if replacement.is_none() {
                assert_eq!(task["state"]["name"], "QUEUED");
            } else {
                assert_eq!(task["state"]["for"], "owner");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_stays_resolved_when_the_blocked_turn_ends_after_the_answer() {
    for (seat, end_ask) in [
        ("seat-a", None),
        ("seat-a", Some("q-0123abcd")),
        ("seat-a", Some("q-1234abcd")),
        ("seat-b", None),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, start, mut end] = worker_turn("assign", "coordinator");
        let mut blocked = example("evt.roles.blocked.v1", "blocked");
        blocked["env"]["seat"] = json!(seat);
        let mut answer = example("evt.owner.answer.v1", "accept");
        answer["env"]["about"] = json!({"repo":"demo","issue":12});
        blocked["env"]["about"]["ask"] = answer["body"]["id"].clone();
        end["body"]["outcome"] = json!("blocked");
        if let Some(ask) = end_ask {
            end["env"]["about"]["ask"] = json!(ask);
        }
        for (i, event) in [taken, start, blocked, answer].into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), 5).await;
            let task = get(&c, "task.demo.12").await;
            if seat != "seat-a" || end_ask == Some("q-1234abcd") {
                assert_eq!(task["state"]["for"], "owner");
            } else {
                assert_eq!(task["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_respects_an_unblock_before_the_anonymous_blocked_turn_ends() {
    for (unblocked, new_question) in [(false, false), (true, false), (true, true)] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, start, mut end] = worker_turn("assign", "coordinator");
        end["body"]["outcome"] = json!("blocked");
        let blocked = example("evt.roles.blocked.v1", "blocked");
        for (i, event) in [taken, start, blocked].into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        if unblocked {
            let mut unblock = park();
            unblock["body"]["action"] = json!("unblock");
            apply(&p, &c, unblock, 4).await;
        }
        if new_question {
            end["env"]["about"]["ask"] = json!("q-1234abcd");
        }
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), 5).await;
            let task = get(&c, "task.demo.12").await;
            if unblocked && !new_question {
                assert_eq!(task["state"]["name"], "QUEUED");
            } else {
                assert_eq!(task["state"]["for"], "owner");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_does_not_return_after_review() {
    let mut review = decision("review", 115924);
    review["body"]["to"] = json!("seat-r");
    for (seq, resume) in [(1, example("evt.roles.ready.v1", "ready")), (2, review)] {
        let (_, c) = context();
        let p = Projector::default();
        let key = "task.demo.12";
        // A review is asked for once there has been a Ready.
        if seq == 2 {
            apply(&p, &c, readied("demo", 12), 1).await;
        }
        apply(&p, &c, example("evt.roles.blocked.v1", "blocked"), seq).await;
        apply(&p, &c, resume, seq + 1).await;
        assert_eq!(get(&c, key).await["state"]["for"], "review");
        let receipt = example("evt.roles.receipt.v2", "findings");
        apply(&p, &c, receipt, seq + 2).await;
        assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn late_assignment_cannot_clear_the_owner_wait_of_its_own_turn() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    let mut end = example("evt.bridge.turn.v2", "ended");
    end["body"]["outcome"] = json!("blocked");
    let mut route = decision("assign", 115923);
    route["body"]["note"]["id"] = end["body"]["notes"][0]["id"].clone();
    apply(&p, &c, end, 1).await;
    apply(&p, &c, route, 2).await;
    assert_eq!(get(&c, key).await["state"]["for"], "owner");
    apply(&p, &c, example("evt.bridge.seat.v1", "bound"), 3).await;
    assert_eq!(get(&c, key).await["state"]["for"], "turn");
}

#[tokio::test]
async fn owner_wait_after_park_ends_on_assignment_or_a_new_turn() {
    for assign in [true, false] {
        let (_, c) = context();
        let p = Projector::default();
        let key = "task.demo.12";
        apply(&p, &c, park(), 1).await;
        let mut route = decision("assign", 115923);
        route["body"]["note"]["id"] = json!("note-0007-7c1e");
        if assign {
            apply(&p, &c, route, 2).await;
            assert_eq!(get(&c, key).await["state"]["for"], "turn");
        } else {
            route["body"]["state"] = json!("not-acted");
            route["body"].as_object_mut().unwrap().remove("note");
            apply(&p, &c, route, 2).await;
            assert_eq!(get(&c, key).await["state"]["for"], "owner");
        }
        apply(&p, &c, example("evt.bridge.turn.v2", "started"), 3).await;
        assert_eq!(get(&c, key).await["state"]["name"], "CODING");
        apply(&p, &c, example("evt.bridge.turn.v2", "ended"), 4).await;
        assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn owner_wait_survives_a_decision_for_a_note_taken_before_park() {
    let (_, c) = context();
    let p = Projector::default();
    let mut taken = example("evt.bridge.note.v1", "taken");
    taken["body"]["seat"]["role"] = json!("impl");
    taken["body"]["kind"] = json!("note.assign");
    let mut assign = decision("assign", 115923);
    assign["body"]["note"]["id"] = taken["body"]["note"].clone();
    // Discover the earlier delivery after the decision, then replay from storage.
    apply(&p, &c, park(), 2).await;
    apply(&p, &c, assign, 3).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "turn");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, taken.clone(), 1).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["slot"]["seq"], 115923);
        assert_eq!(task["state"]["for"], "owner");
    }
}

fn bound_assignment() -> (Value, Value) {
    let mut bound = example("evt.bridge.seat.v1", "bound");
    let start = example("evt.bridge.turn.v2", "started");
    bound["env"]["sender"] = start["env"]["sender"].clone();
    for field in ["host", "account"] {
        bound["body"][field] = start["body"][field].clone();
        bound["body"]["binding"][field] = start["body"][field].clone();
    }
    bound["body"]["binding"]["number"] = start["body"]["binding"].clone();
    let mut assign = example("evt.coordinator.decision.v2", "v3-assign-binds-a-worker");
    assign["env"]["about"] = bound["body"]["task"].clone();
    assign["body"]["binding"] = bound["body"]["binding"].clone();
    assign["body"]["binding"]["worker"] = bound["body"]["seat"].clone();
    (bound, assign)
}

#[tokio::test]
async fn owner_wait_uses_the_first_observation_of_a_binding() {
    let (bound, assign) = bound_assignment();
    for (first, late) in [(&bound, &assign), (&assign, &bound)] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, first.clone(), 1).await;
        apply(&p, &c, park(), 2).await;
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, late.clone(), 3).await;
            assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
        }
        let mut fresh = late.clone();
        fresh["body"]["binding"]["number"] = json!(3);
        apply(&p, &c, fresh, 4).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "turn");
    }
}

#[tokio::test]
async fn owner_wait_survives_the_assignment_turn_of_an_earlier_binding() {
    let (bound, assign) = bound_assignment();
    let id = json!(format!("assign-{}", assign["body"]["trigger"]));
    let [mut taken, mut start, mut end] = worker_turn("assign", "coordinator");
    taken["body"]["note"] = id.clone();
    for turn in [&mut start, &mut end] {
        turn["body"]["notes"][0]["id"] = id.clone();
    }
    let (_, c) = context();
    let p = Projector::default();
    for (i, event) in [bound, park(), assign, taken, start]
        .into_iter()
        .enumerate()
    {
        apply(&p, &c, event, i as u64 + 1).await;
    }
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, end.clone(), 6).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["slot"]["seq"], 115923);
        assert_eq!(task["state"]["for"], "owner");
    }
    apply(&p, &c, decision("assign", 115924), 7).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "turn");
}

#[tokio::test]
async fn a_fresh_assignment_on_an_old_binding_can_confirm_recovery_after_admission() {
    let (_, c) = context();
    let p = Projector::default();
    let (bound, _) = bound_assignment();
    let [taken, start, end] = worker_turn("assign", "coordinator");
    let mut fresh = decision("assign", 115923);
    fresh["body"]["note"]["id"] = taken["body"]["note"].clone();
    for (i, event) in [bound, park(), taken, start, end].into_iter().enumerate() {
        apply(&p, &c, event, i as u64 + 1).await;
    }
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, fresh.clone(), 6).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn owner_wait_needs_current_review_evidence_in_either_decision_order() {
    check_headless_turn("review").await;
}

#[tokio::test]
async fn owner_wait_needs_the_sendback_head_when_admission_precedes_the_decision() {
    check_headless_turn("sendback").await;
}

async fn check_headless_turn(kind: &str) {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for target in [Some(&a), Some(&b), None] {
        for decision_place in [5, 7, 8] {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, forge_pr_at("opened", &a), 1).await;
            apply(&p, &c, ready_for(12, &a), 2).await;
            apply(&p, &c, forge_pr_at("synchronized", &b), 3).await;
            apply(&p, &c, park(), 4).await;
            let [taken, mut start, mut end] = worker_turn(kind, "coordinator");
            // A sendback for A can find B checked out. A reviewer sees the requested head.
            let checkout = if kind == "sendback" {
                &b
            } else {
                target.unwrap_or(&a)
            };
            start["body"]["start_head"] = json!(checkout);
            end["body"]["start_head"] = json!(checkout);
            end["body"]["end_head"] = json!(checkout);
            let mut route = decision(kind, 115923);
            route["body"]["note"]["id"] = taken["body"]["note"].clone();
            route["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18});
            if let Some(head) = target {
                route["env"]["about"]["head"] = json!(head);
            }
            let mut events = vec![taken, start, end];
            events.insert(decision_place - 5, route);
            let last = events.pop().unwrap();
            for (i, event) in events.into_iter().enumerate() {
                apply(&p, &c, event, i as u64 + 5).await;
            }
            if decision_place == 8 {
                assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
            }
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, last.clone(), 8).await;
                let task = get(&c, "task.demo.12").await;
                if kind == "sendback" {
                    assert_eq!(task["slot"]["seq"], 115923);
                }
                if target != Some(&b) {
                    assert_eq!(task["state"]["for"], "owner");
                } else {
                    assert_eq!(task["state"]["name"], "QUEUED");
                }
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_requires_a_target_for_each_coalesced_sendback() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for (primary, target) in [(&b, &a), (&b, &b), (&a, &b)] {
        let (_, c) = context();
        let p = Projector::default();
        let [result, mut start, mut end] = worker_turn("test", "tester");
        let [mut sendback, _, _] = worker_turn("sendback", "coordinator");
        sendback["body"]["note"] = json!("note-0008-7c1e");
        start["env"]["about"] =
            json!({"repo":"demo","issue":12,"pr":18,"head":primary,"ask":"custom-run"});
        for turn in [&mut start, &mut end] {
            turn["body"]["start_head"] = json!(b);
            turn["body"]["notes"].as_array_mut().unwrap().push(json!({
                "id":sendback["body"]["note"],"seq":115924,"kind":"sendback","from":"coordinator"
            }));
        }
        end["body"]["end_head"] = json!(b);
        let mut route = decision("sendback", 115924);
        route["body"]["note"]["id"] = sendback["body"]["note"].clone();
        route["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":target});
        let events = [
            forge_pr_at("opened", &a),
            ready_for(12, &a),
            forge_pr_at("synchronized", &b),
            park(),
            result,
            sendback,
            start,
        ];
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "FIXING");
        apply(&p, &c, end, 8).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, route.clone(), 9).await;
            let task = get(&c, "task.demo.12").await;
            assert_eq!(task["slot"]["seq"], 115924);
            if target == &a {
                assert_eq!(task["state"]["for"], "owner");
            } else {
                assert_eq!(task["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_needs_an_open_target_for_a_late_sendback() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for (closed, head_only) in [(true, false), (false, false), (true, true), (false, true)] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, mut start, mut end] = worker_turn("sendback", "coordinator");
        start["body"]["start_head"] = json!(b);
        end["body"]["start_head"] = json!(b);
        end["body"]["end_head"] = json!(b);
        let mut route = decision("sendback", 115923);
        route["body"]["note"]["id"] = taken["body"]["note"].clone();
        route["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":b});
        if head_only {
            route["env"]["about"].as_object_mut().unwrap().remove("pr");
        }
        apply(&p, &c, forge_pr_at("opened", &a), 1).await;
        apply(&p, &c, ready_for(12, &a), 2).await;
        apply(&p, &c, forge_pr_at("synchronized", &b), 3).await;
        if closed {
            apply(&p, &c, close_at(&b), 4).await;
        }
        apply(&p, &c, park(), 5).await;
        apply(&p, &c, taken, 6).await;
        apply(&p, &c, start, 7).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "FIXING");
        let restored = Projector::default();
        for handler in [&p, &restored] {
            apply(handler, &c, end.clone(), 8).await;
            let task = get(&c, "task.demo.12").await;
            assert_eq!(task.get("pr").is_none(), closed);
            assert_eq!(task["state"]["for"], "owner");
        }
        for handler in [&restored, &Projector::default()] {
            apply(handler, &c, route.clone(), 9).await;
            let task = get(&c, "task.demo.12").await;
            assert_eq!(task["slot"]["seq"], 115923);
            if closed {
                assert_eq!(task["state"]["for"], "owner");
            } else {
                assert_eq!(task["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_rechecks_a_sendback_target_at_admission() {
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    for (pushed, push_place, park_first, delivery_head) in [
        (&b, 6, true, Some(&b)),
        (&b, 4, true, Some(&b)),
        (&b, 6, false, Some(&b)),
        (&b, 6, true, Some(&a)),
        (&b, 6, true, None),
        (&c, 6, true, None),
    ] {
        let (_, ctx) = context();
        let p = Projector::default();
        let [mut taken, mut start, mut end] = worker_turn("sendback", "coordinator");
        let mut route = decision("sendback", 115923);
        route["body"]["note"]["id"] = taken["body"]["note"].clone();
        route["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":b});
        if let Some(head) = delivery_head {
            taken["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":head});
        }
        // Even a current checkout cannot retarget a sendback for B to C.
        start["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":pushed});
        start["body"]["start_head"] = json!(pushed);
        end["body"]["start_head"] = json!(pushed);
        end["body"]["end_head"] = json!(pushed);
        let mut events = vec![
            forge_pr_at("opened", &a),
            ready_for(12, &a),
            route,
            taken,
            start,
        ];
        events.insert(if park_first { 2 } else { 3 }, park());
        events.insert(push_place - 1, forge_pr_at("synchronized", pushed));
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &ctx, event, i as u64 + 1).await;
        }
        assert_eq!(get(&ctx, "task.demo.12").await["state"]["name"], "FIXING");
        for handler in [&p, &Projector::default()] {
            apply(handler, &ctx, end.clone(), 8).await;
            let task = get(&ctx, "task.demo.12").await;
            assert_eq!(task["slot"]["seq"], 115923);
            if pushed == &b && park_first && delivery_head != Some(&a) {
                assert_eq!(task["state"]["name"], "QUEUED");
            } else {
                assert_eq!(task["state"]["for"], "owner");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_survives_a_stale_sendback_without_losing_its_slot() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    apply(&p, &c, forge_pr_at("opened", &a), 1).await;
    apply(&p, &c, ready_for(12, &a), 2).await;
    apply(&p, &c, forge_pr_at("synchronized", &b), 3).await;
    apply(&p, &c, park(), 4).await;
    for (place, head, wait) in [(5, &a, "owner"), (6, &a, "owner"), (7, &b, "turn")] {
        let mut route = decision("sendback", 115920 + place);
        route["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":head});
        if place == 6 {
            route["env"]["about"].as_object_mut().unwrap().remove("pr");
        }
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, route.clone(), place).await;
            let task = get(&c, "task.demo.12").await;
            assert_eq!(task["pr"]["head"], b);
            assert_eq!(task["slot"]["seq"], 115925);
            assert_eq!(task["state"]["for"], wait);
        }
    }
}

fn findings_at(head: &str) -> Value {
    let mut receipt = example("evt.roles.receipt.v2", "findings");
    receipt["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":head});
    receipt["body"]["pr"] = json!(18);
    receipt["body"]["head"] = json!(head);
    receipt
}

#[tokio::test]
async fn confirmed_ready_resolves_only_an_earlier_owner_wait() {
    for parked_first in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let b = "b".repeat(40);
        apply(&p, &c, forge_pr_at("opened", &"a".repeat(40)), 1).await;
        let mut events = [ready_for(12, &b), park()];
        if parked_first {
            events.reverse();
        }
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 2).await;
        }
        apply(&p, &c, forge_pr_at("synchronized", &b), 4).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "review");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, findings_at(&b), 5).await;
            let task = get(&c, "task.demo.12").await;
            if parked_first {
                assert_eq!(task["state"]["name"], "QUEUED");
            } else {
                assert_eq!(task["state"]["for"], "owner");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_survives_an_unrelated_answer_on_the_same_task() {
    let mut answer = example("evt.owner.answer.v1", "accept");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    let mut other = park();
    other["env"]["about"]["ask"] = json!("q-1234abcd");
    for block in [park(), other] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, example("evt.roles.question.v1", "ask"), 1).await;
        apply(&p, &c, block, 2).await;
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, answer.clone(), 3).await;
            assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
        }
        let [taken, start, end] = worker_turn("answer", "owner");
        apply(&p, &c, taken, 4).await;
        apply(&p, &c, start, 5).await;
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), 6).await;
            assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
        }
    }
}

#[tokio::test]
async fn owner_wait_survives_an_unrelated_custom_test_turn() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, park(), 1).await;
    let mut result = example("evt.tester.run.v1", "custom-ended");
    result["env"]["about"] = json!({"repo":"demo","issue":12,"ask":"custom-run"});
    result["body"]["task"] = json!({"repo":"demo","issue":12});
    apply(&p, &c, result, 2).await;
    let [taken, mut start, end] = worker_turn("test", "tester");
    start["env"]["about"]["ask"] = json!("custom-run");
    apply(&p, &c, taken, 3).await;
    apply(&p, &c, start, 4).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, end.clone(), 5).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
    }
}

#[tokio::test]
async fn owner_wait_uses_each_coalesced_result_at_its_own_place() {
    for (request, notice_asks) in [
        ("first", true),
        ("first", false),
        ("second", true),
        ("second", false),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut block = park();
        block["env"]["about"]["ask"] = json!(request);
        let [mut first, mut start, mut end] = worker_turn("test", "tester");
        let mut second = first.clone();
        second["body"]["note"] = json!("note-0008-7c1e");
        if notice_asks {
            first["env"]["about"]["ask"] = json!("first");
            second["env"]["about"]["ask"] = json!("second");
            start["env"]["about"]["ask"] = json!("first");
        } else {
            // With only the turn's ask, the cause sequence identifies the result.
            start["env"]["about"]["ask"] = json!(request);
            if request == "second" {
                start["body"]["note"]["seq"] = json!(115924);
            }
        }
        for turn in [&mut start, &mut end] {
            let notes = turn["body"]["notes"].as_array_mut().unwrap();
            notes.push(
                json!({"id":second["body"]["note"],"seq":115924,"kind":"test","from":"tester"}),
            );
        }
        for (i, event) in [first, block, second, start].into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), 5).await;
            let task = get(&c, "task.demo.12").await;
            if request == "first" {
                assert_eq!(task["state"]["for"], "owner");
            } else {
                assert_eq!(task["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_checks_each_coalesced_result_against_its_own_head() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for (primary, secondary, push_place, parked_first) in [
        (&a, &b, 3, true),
        (&b, &b, 3, true),
        (&b, &a, 3, true),
        (&a, &b, 5, true),
        (&a, &b, 6, true),
        (&a, &b, 6, false),
        (&a, &b, 7, true),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut block = park();
        block["env"]["about"]["ask"] = json!("second");
        if push_place == 3 {
            block["env"]["about"]["pr"] = json!(18);
            block["env"]["about"]["head"] = json!(b);
        }
        let [mut first, mut start, mut end] = worker_turn("test", "tester");
        let mut second = first.clone();
        second["body"]["note"] = json!("note-0008-7c1e");
        first["env"]["about"] =
            json!({"repo":"demo","issue":12,"pr":18,"head":primary,"ask":"first"});
        start["env"]["about"] = first["env"]["about"].clone();
        second["env"]["about"] = json!({"repo":"demo","issue":12,"head":secondary,"ask":"second"});
        if secondary == &b {
            second["env"]["about"]["pr"] = json!(18);
        }
        for turn in [&mut start, &mut end] {
            turn["body"]["notes"].as_array_mut().unwrap().push(json!({
                "id":second["body"]["note"],"seq":115924,"kind":"test","from":"tester"
            }));
        }
        let mut events = vec![
            forge_pr_at("opened", &a),
            ready_for(12, &a),
            first,
            second,
            start,
        ];
        events.insert(if parked_first { 2 } else { 4 }, block);
        // Push before both deliveries, between them, after both or after admission.
        events.insert(push_place - 1, forge_pr_at("synchronized", &b));
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), 8).await;
            let task = get(&c, "task.demo.12").await;
            if secondary == &b && parked_first && push_place < 7 {
                assert_eq!(task["state"]["name"], "QUEUED");
            } else {
                assert_eq!(task["state"]["for"], "owner");
            }
        }
    }
}

fn coalesced_test_results(head: &str, numbered: bool) -> [Value; 5] {
    let mut block = park();
    block["env"]["about"]["ask"] = json!("second");
    let [mut first, mut start, mut end] = worker_turn("test", "tester");
    let mut second = first.clone();
    second["body"]["note"] = json!("note-0008-7c1e");
    first["env"]["about"]["ask"] = json!("first");
    start["env"]["about"] = first["env"]["about"].clone();
    second["env"]["about"] = json!({"repo":"demo","issue":12,"head":head,"ask":"second"});
    if numbered {
        second["env"]["about"]["pr"] = json!(18);
    }
    for turn in [&mut start, &mut end] {
        turn["body"]["notes"].as_array_mut().unwrap().push(json!({
            "id":second["body"]["note"],"seq":115924,"kind":"test","from":"tester"
        }));
    }
    [block, first, second, start, end]
}

fn headless_open_and_link() -> [Value; 2] {
    let mut open = example("evt.forge.pr.v1", "opened");
    open["env"]["about"] = json!({"repo":"demo","pr":18});
    let mut link = example("evt.tester.run.v1", "custom-ended");
    link["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18});
    link["body"]["task"] = json!({"repo":"demo","issue":12});
    [open, link]
}

#[tokio::test]
async fn owner_wait_checks_a_pr_whose_first_head_arrives_on_close() {
    let (b, c) = ("b".repeat(40), "c".repeat(40));
    for (link_place, numbered, next_pr) in [
        (2, false, None),
        (2, true, None),
        (1, false, None),
        (3, false, None),
        (2, false, Some((19, &c))),
        (2, false, Some((18, &b))),
    ] {
        let (_, ctx) = context();
        let p = Projector::default();
        let [open, link] = headless_open_and_link();
        let mut events = vec![open, close_at(&b)];
        events.insert(link_place - 1, link);
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &ctx, event, i as u64 + 1).await;
        }
        let pr = get(&ctx, "pr.demo.18").await;
        assert_eq!(pr["task"]["issue"], 12);
        assert_eq!(pr["head"], b);
        assert_eq!(pr["closed"], true);
        assert!(get(&ctx, "task.demo.12").await.get("pr").is_none());
        if let Some((number, head)) = next_pr {
            let mut next = forge_pr_at("opened", head);
            next["env"]["about"] = json!({"repo":"demo","issue":12,"pr":number,"head":head});
            apply(&p, &ctx, next, 4).await;
        }
        let [block, first, second, start, end] = coalesced_test_results(&b, numbered);
        for (i, event) in [block, first, second, start].into_iter().enumerate() {
            apply(&p, &ctx, event, i as u64 + 5).await;
        }
        assert_eq!(get(&ctx, "task.demo.12").await["state"]["name"], "CODING");
        let mut states = Vec::new();
        for handler in [&p, &Projector::default()] {
            apply(handler, &ctx, end.clone(), 9).await;
            let task = get(&ctx, "task.demo.12").await;
            assert_eq!(task["pr"]["number"].as_u64(), next_pr.map(|(n, _)| n));
            states.push(task["state"].clone());
        }
        assert_eq!(states[0], states[1]);
        if next_pr == Some((18, &b)) {
            assert_eq!(states[0]["name"], "QUEUED");
        } else {
            assert_eq!(states[0]["for"], "owner");
        }
    }
}

#[tokio::test]
async fn owner_wait_requires_the_reopened_head_to_be_confirmed_before_admission() {
    let (b, c) = ("b".repeat(40), "c".repeat(40));
    for numbered in [false, true] {
        for (confirmation, head, before) in [
            ("read", &c, false),
            ("read", &b, false),
            ("read", &b, true),
            ("read", &c, true),
            ("opened", &b, true),
            ("opened", &c, true),
            ("synchronized", &b, true),
            ("synchronized", &c, true),
        ] {
            let (_, ctx) = context();
            let p = Projector::default();
            let [open, link] = headless_open_and_link();
            let [block, first, second, start, end] = coalesced_test_results(&b, numbered);
            let mut events = vec![open.clone(), link, close_at(&b), block, first, second];
            if confirmation != "opened" {
                events.push(open);
            }
            let confirm = forge_pr_at(confirmation, head);
            if before {
                events.push(confirm.clone());
            }
            events.push(start);
            let end_place = events.len() as u64 + 1;
            for (i, event) in events.into_iter().enumerate() {
                apply(&p, &ctx, event, i as u64 + 1).await;
            }
            let restored = Projector::default();
            let mut states = Vec::new();
            for handler in [&p, &restored] {
                apply(handler, &ctx, end.clone(), end_place).await;
                states.push(get(&ctx, "task.demo.12").await["state"].clone());
            }
            assert_eq!(states[0], states[1]);
            if !before {
                for handler in [&restored, &Projector::default()] {
                    apply(handler, &ctx, confirm.clone(), end_place + 1).await;
                    let task = get(&ctx, "task.demo.12").await;
                    assert_eq!(task["pr"]["head"], *head);
                    assert_eq!(task["state"], states[0]);
                }
            }
            if before && head == &b {
                assert_eq!(states[0]["name"], "QUEUED");
            } else {
                assert_eq!(states[0]["for"], "owner");
            }
        }
    }
}

fn head_only_ready(issue: u64, head: &str) -> Value {
    let mut ready = ready_for(issue, head);
    ready["env"]["about"].as_object_mut().unwrap().remove("pr");
    ready
}

#[tokio::test]
async fn owner_wait_defers_ready_on_the_inherited_head_until_confirmation() {
    let (b, c) = ("b".repeat(40), "c".repeat(40));
    for ready in [head_only_ready(12, &b), ready_for(12, &b)] {
        for head in [&c, &b] {
            for ready_at in 0..=2 {
                let (_, ctx) = context();
                let p = Projector::default();
                let [open, link] = headless_open_and_link();
                for (i, event) in [open.clone(), link, close_at(&b), park()]
                    .into_iter()
                    .enumerate()
                {
                    apply(&p, &ctx, event, i as u64 + 1).await;
                }
                // Ready can arrive while closed, during reopening, or after the read.
                let mut events = vec![open, forge_pr_at("read", head)];
                events.insert(ready_at, ready.clone());
                for (i, event) in events.into_iter().enumerate() {
                    let expected = if i == 2 && head == &b {
                        "review"
                    } else {
                        "owner"
                    };
                    let mut states = Vec::new();
                    for handler in [&p, &Projector::default()] {
                        apply(handler, &ctx, event.clone(), i as u64 + 5).await;
                        states.push(get(&ctx, "task.demo.12").await["state"].clone());
                    }
                    assert_eq!(states[0], states[1]);
                    assert_eq!(states[0]["for"], expected, "Ready at {ready_at}, step {i}");
                }
                if head == &c {
                    for handler in [&p, &Projector::default()] {
                        apply(handler, &ctx, forge_pr_at("synchronized", &b), 8).await;
                        assert_eq!(get(&ctx, "task.demo.12").await["state"]["for"], "owner");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_head_only_ready_cannot_reassign_a_pr_at_confirmation() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for (pending, review) in [
        (vec![ready_for(17, &b), head_only_ready(12, &b)], true),
        (vec![head_only_ready(12, &b), ready_for(17, &a)], false),
        (
            vec![
                head_only_ready(12, &b),
                ready_for(17, &a),
                head_only_ready(17, &b),
            ],
            true,
        ),
    ] {
        let (_, ctx) = context();
        let p = Projector::default();
        let mut events = vec![forge_pr_at("opened", &a), ready_for(12, &a), park()];
        // Task 17 can supply its own head-only Ready after taking over A.
        events.extend(pending);
        let push = events.len() as u64 + 1;
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &ctx, event, i as u64 + 1).await;
        }
        for handler in [&p, &Projector::default()] {
            apply(handler, &ctx, forge_pr_at("synchronized", &b), push).await;
            assert_eq!(get(&ctx, "pr.demo.18").await["task"]["issue"], 17);
            assert_eq!(get(&ctx, "task.demo.12").await["state"]["for"], "owner");
            let task = get(&ctx, "task.demo.17").await;
            assert_eq!(task["state"]["for"] == "review", review);
        }
    }
}

#[tokio::test]
async fn owner_wait_keeps_the_numbered_ready_link_and_place_after_head_only_ready() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for later_head_only in [false, true] {
        for parked_first in [true, false] {
            let (_, ctx) = context();
            let p = Projector::default();
            let mut events = vec![forge_pr_at("opened", &a), ready_for(12, &a)];
            let mut pending = [park(), ready_for(12, &b)];
            if !parked_first {
                pending.reverse();
            }
            events.extend(pending);
            if later_head_only {
                events.push(head_only_ready(12, &b));
            }
            events.push(ready_for(17, &a));
            let push = events.len() as u64 + 1;
            for (i, event) in events.into_iter().enumerate() {
                apply(&p, &ctx, event, i as u64 + 1).await;
            }
            assert_eq!(get(&ctx, "pr.demo.18").await["task"]["issue"], 17);
            assert_eq!(get(&ctx, "task.demo.12").await["state"]["for"], "owner");
            for handler in [&p, &Projector::default()] {
                apply(handler, &ctx, forge_pr_at("synchronized", &b), push).await;
                assert_eq!(get(&ctx, "pr.demo.18").await["task"]["issue"], 12);
                let task = get(&ctx, "task.demo.12").await;
                assert_eq!(task["pr"], json!({"number":18,"head":b}));
                assert_eq!(task["state"]["for"], "review");
                assert!(get(&ctx, "task.demo.17").await.get("pr").is_none());
            }
            // Once review ends, only a park newer than the numbered Ready survives.
            for handler in [&p, &Projector::default()] {
                apply(handler, &ctx, findings_at(&b), push + 1).await;
                let task = get(&ctx, "task.demo.12").await;
                if parked_first {
                    assert_eq!(task["state"]["name"], "QUEUED");
                } else {
                    assert_eq!(task["state"]["for"], "owner");
                }
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_recovers_head_only_ready_after_a_temporary_takeover() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for competing in [false, true] {
        for parked_first in [true, false] {
            let mut events = vec![forge_pr_at("opened", &a), ready_for(12, &a)];
            let mut pending = [park(), head_only_ready(12, &b)];
            if !parked_first {
                pending.reverse();
            }
            events.extend(pending);
            events.push(ready_for(17, &a));
            if competing {
                events.push(head_only_ready(17, &b));
            }
            let mut restore = forge_pr_at("read", &a);
            restore["env"]["about"]["issue"] = json!(12);
            events.push(restore);
            assert_confirmed_ready(events, forge_pr_at("synchronized", &b), 12, parked_first).await;
        }
    }
}

#[tokio::test]
async fn owner_wait_uses_the_named_tasks_ready_despite_another_numbered_ready() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for competing in [false, true] {
        for parked_first in [true, false] {
            let mut events = vec![forge_pr_at("opened", &a), ready_for(12, &a)];
            if competing {
                events.push(ready_for(12, &b));
            }
            events.push(ready_for(17, &a));
            let mut block = park();
            block["env"]["about"]["issue"] = json!(17);
            let mut pending = [block, head_only_ready(17, &b)];
            if !parked_first {
                pending.reverse();
            }
            events.extend(pending);
            let mut push = forge_pr_at("synchronized", &b);
            push["env"]["about"]["issue"] = json!(17);
            assert_confirmed_ready(events, push, 17, parked_first).await;
        }
    }
}

#[tokio::test]
async fn owner_wait_selects_the_latest_numbered_ready_unless_forge_names_the_task() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for named in [false, true] {
        let issue = if named { 17 } else { 12 };
        let mut block = park();
        block["env"]["about"]["issue"] = json!(issue);
        let events = vec![
            forge_pr_at("opened", &a),
            ready_for(17, &a),
            block,
            ready_for(17, &b),
            ready_for(12, &b),
        ];
        let mut push = forge_pr_at("synchronized", &b);
        if named {
            push["env"]["about"]["issue"] = json!(issue);
        }
        assert_confirmed_ready(events, push, issue, true).await;
    }
}

#[tokio::test]
async fn owner_wait_keeps_another_tasks_pending_ready_across_a_provisional_head_move() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let events = vec![
        ready_for(12, &a),
        park(),
        head_only_ready(12, &b),
        ready_for(17, &b),
    ];
    let mut push = forge_pr_at("synchronized", &b);
    push["env"]["about"]["issue"] = json!(12);
    assert_confirmed_ready(events, push, 12, true).await;
}

#[tokio::test]
async fn owner_wait_keeps_ready_when_a_forge_read_displaces_a_provisional_head() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for competing in [false, true] {
        for parked_first in [true, false] {
            let mut events = vec![ready_for(12, &a), findings_at(&a)];
            let mut pending = [park(), head_only_ready(12, &b)];
            if !parked_first {
                pending.reverse();
            }
            events.extend(pending);
            if competing {
                events.push(ready_for(17, &b));
            }
            // Forge still sees A when it first reads the PR. B arrives later.
            let mut read = forge_pr_at("read", &a);
            read["env"]["about"]["issue"] = json!(12);
            events.push(read);
            let mut push = forge_pr_at("synchronized", &b);
            push["env"]["about"]["issue"] = json!(12);
            assert_confirmed_ready(events, push, 12, parked_first).await;
        }
    }
}

#[tokio::test]
async fn owner_wait_accepts_a_fresh_ready_for_a_displaced_provisional_head() {
    check_ready_after_restoring_a(false).await;
}

#[tokio::test]
async fn owner_wait_updates_a_pre_park_ready_for_a_displaced_provisional_head() {
    check_ready_after_restoring_a(true).await;
}

async fn check_ready_after_restoring_a(earlier_ready: bool) {
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    for (competing, confirmed) in [
        (None, false),
        (Some(&c), false),
        (Some(&b), true),
        (Some(&b), false),
    ] {
        let mut events = vec![ready_for(12, &a), findings_at(&a)];
        if earlier_ready {
            events.push(head_only_ready(12, &b));
        }
        events.push(park());
        if let Some(head) = competing {
            events.push(ready_for(17, head));
        }
        if confirmed {
            let mut read = forge_pr_at("read", &b);
            read["env"]["about"]["issue"] = json!(17);
            events.push(read);
        }
        let mut restore = forge_pr_at("read", &a);
        restore["env"]["about"]["issue"] = json!(12);
        events.extend([restore, head_only_ready(12, &b)]);

        let (_, ctx) = context();
        let p = Projector::default();
        let place = events.len() as u64 + 1;
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &ctx, event, i as u64 + 1).await;
        }
        assert_eq!(get(&ctx, "task.demo.12").await["state"]["for"], "owner");
        let mut push = forge_pr_at("synchronized", &b);
        push["env"]["about"]["issue"] = json!(12);
        let mut states = Vec::new();
        for (i, event) in [push, findings_at(&b)].into_iter().enumerate() {
            let seq = place + i as u64;
            apply(&p, &ctx, event.clone(), seq).await;
            let task = get(&ctx, "task.demo.12").await;
            assert_eq!(task["pr"]["head"], b);
            apply(&Projector::default(), &ctx, event, seq).await;
            assert_eq!(get(&ctx, "task.demo.12").await, task);
            states.push(task["state"].clone());
        }
        if confirmed {
            assert_eq!(states[0]["for"], "owner");
            assert_eq!(states[1]["for"], "owner");
        } else {
            assert_eq!(states[0]["for"], "review");
            assert_eq!(states[1]["name"], "QUEUED");
        }
    }
}

#[tokio::test]
async fn owner_wait_does_not_repeat_a_settled_ready_when_forge_confirms_the_current_head() {
    let a = "a".repeat(40);
    let (_, ctx) = context();
    let p = Projector::default();
    for (i, event) in [
        ready_for(12, &a),
        head_only_ready(12, &a),
        findings_at(&a),
        park(),
    ]
    .into_iter()
    .enumerate()
    {
        apply(&p, &ctx, event, i as u64 + 1).await;
    }
    for handler in [&p, &Projector::default()] {
        apply(handler, &ctx, forge_pr_at("read", &a), 5).await;
        assert_eq!(get(&ctx, "task.demo.12").await["state"]["for"], "owner");
    }
}

async fn assert_confirmed_ready(events: Vec<Value>, push: Value, issue: u64, parked_first: bool) {
    let (_, ctx) = context();
    let p = Projector::default();
    let place = events.len() as u64 + 1;
    for (i, event) in events.into_iter().enumerate() {
        apply(&p, &ctx, event, i as u64 + 1).await;
    }
    let key = format!("task.demo.{issue}");
    let mut states = Vec::new();
    for handler in [&p, &Projector::default()] {
        apply(handler, &ctx, push.clone(), place).await;
        assert_eq!(get(&ctx, "pr.demo.18").await["task"]["issue"], issue);
        let task = get(&ctx, &key).await;
        assert_eq!(task["pr"]["head"], push["env"]["about"]["head"]);
        states.push(task["state"].clone());
    }
    assert_eq!(states[0], states[1]);
    assert_eq!(states[0]["for"], "review");

    // A review wait takes precedence over an owner wait. Settle review
    // to check ordering against this task's original Ready.
    let mut receipt = findings_at(push["env"]["about"]["head"].as_str().unwrap());
    receipt["env"]["about"]["issue"] = json!(issue);
    for handler in [&p, &Projector::default()] {
        apply(handler, &ctx, receipt.clone(), place + 1).await;
        let task = get(&ctx, &key).await;
        if parked_first {
            assert_eq!(task["state"]["name"], "QUEUED");
        } else {
            assert_eq!(task["state"]["for"], "owner");
        }
    }
}

#[tokio::test]
async fn owner_wait_accepts_head_only_ready_before_the_first_pr() {
    let (_, ctx) = context();
    let p = Projector::default();
    apply(&p, &ctx, park(), 1).await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &ctx, head_only_ready(12, &"b".repeat(40)), 2).await;
        let task = get(&ctx, "task.demo.12").await;
        assert!(task.get("pr").is_none());
        assert_eq!(task["state"]["for"], "review");
    }
}

#[tokio::test]
async fn owner_wait_before_a_tasks_first_pr_ignores_another_tasks_closure() {
    let b = "b".repeat(40);
    for kind in ["sendback", "review", "signoff"] {
        for decision_first in [true, false] {
            let (_, c) = context();
            let p = Projector::default();
            let [taken, start, end] = worker_turn(kind, "coordinator");
            let mut route = decision(kind, 115923);
            route["body"]["note"]["id"] = taken["body"]["note"].clone();
            let mut events = vec![park(), ready_for(17, &b), close_at(&b), taken, start, end];
            events.insert(if decision_first { 3 } else { 6 }, route);
            if kind == "review" {
                events.insert(0, readied("demo", 12));
            }
            let place = events.len() as u64;
            let last = events.pop().unwrap();
            for (i, event) in events.into_iter().enumerate() {
                apply(&p, &c, event, i as u64 + 1).await;
            }
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, last.clone(), place).await;
                assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_ignores_a_secondary_result_for_a_closed_pr() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for (opened, close_place, numbered) in [
        (true, Some(4), false),
        (true, Some(4), true),
        (true, Some(7), false),
        (true, Some(7), true),
        (true, None, false),
        (false, None, false),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let [block, first, second, start, end] = coalesced_test_results(&b, numbered);
        let mut events = Vec::new();
        if opened {
            events.extend([
                forge_pr_at("opened", &a),
                ready_for(12, &a),
                forge_pr_at("synchronized", &b),
            ]);
        }
        events.extend([block, first, second, start]);
        // Close before delivery or between delivery and admission.
        if let Some(place) = close_place {
            events.insert(place - 1, close_at(&b));
        }
        let end_place = events.len() as u64 + 1;
        for (i, event) in events.into_iter().enumerate() {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
        let mut states = Vec::new();
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), end_place).await;
            let task = get(&c, "task.demo.12").await;
            assert_eq!(task.get("pr").is_some(), opened && close_place.is_none());
            states.push(task["state"].clone());
        }
        assert_eq!(states[0], states[1]);
        if close_place.is_some() {
            assert_eq!(states[0]["for"], "owner");
        } else {
            assert_eq!(states[0]["name"], "QUEUED");
        }
    }
}

#[tokio::test]
async fn owner_wait_checks_a_head_supplied_only_by_the_result_turn() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for closed in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut block = park();
        block["env"]["about"]["ask"] = json!("test-request");
        let [taken, mut start, end] = worker_turn("test", "tester");
        start["env"]["about"] = json!({"repo":"demo","issue":12,"head":b,"ask":"test-request"});
        apply(&p, &c, forge_pr_at("opened", &a), 1).await;
        apply(&p, &c, ready_for(12, &a), 2).await;
        apply(&p, &c, forge_pr_at("synchronized", &b), 3).await;
        if closed {
            apply(&p, &c, close_at(&b), 4).await;
        }
        apply(&p, &c, block, 5).await;
        apply(&p, &c, taken, 6).await;
        apply(&p, &c, start, 7).await;
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), 8).await;
            let task = get(&c, "task.demo.12").await;
            if closed {
                assert_eq!(task["state"]["for"], "owner");
            } else {
                assert_eq!(task["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn answer_turn_resolves_only_the_named_owner_wait() {
    for (kind, from, request) in [
        ("answer", "owner", "q-0123abcd"),
        ("test", "tester", "test-request"),
        ("build", "builder", "build-request"),
        ("report", "seat-d", "debug-request"),
    ] {
        for ask in [request, "q-1234abcd"] {
            let (_, c) = context();
            let p = Projector::default();
            let mut block = park();
            block["env"]["about"]["ask"] = json!(request);
            apply(&p, &c, block, 1).await;
            let [taken, mut start, end] = worker_turn(kind, from);
            start["env"]["about"]["ask"] = json!(ask);
            apply(&p, &c, taken, 2).await;
            apply(&p, &c, start, 3).await;
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, end.clone(), 4).await;
                let task = get(&c, "task.demo.12").await;
                if ask == request {
                    assert_eq!(task["state"]["name"], "QUEUED");
                } else {
                    assert_eq!(task["state"]["for"], "owner");
                }
            }
        }
    }
}

#[tokio::test]
async fn owner_wait_survives_an_informational_controller_turn() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, park(), 1).await;
    for (phase, place) in [("started", 2), ("ended", 3)] {
        let mut turn = inbox_turn(phase);
        let body = &mut turn["body"];
        body["task"] = json!({"repo":"demo","issue":12});
        body["notes"] = json!([{"id":"info","kind":"said"}]);
        body.as_object_mut().unwrap().remove("note");
        body.as_object_mut().unwrap().remove("trigger");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, turn.clone(), place).await;
        }
    }
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
}

#[tokio::test]
async fn ready_and_sendback_change_the_active_turn_including_control_work() {
    for control in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut turn = example("evt.bridge.turn.v2", "started");
        if control {
            turn["env"]["seat"] = json!("controller");
            turn["env"]["role"] = json!("controller");
            turn["body"]["role"] = json!("controller");
            turn["body"]["seat"] = json!({"kind":"control","name":"controller"});
            turn["body"].as_object_mut().unwrap().remove("binding");
        }
        apply(&p, &c, turn, 1).await;
        apply(&p, &c, decision("sendback", 115924), 2).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "FIXING");
        apply(&p, &c, example("evt.roles.ready.v1", "ready"), 3).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
    }
}

#[tokio::test]
async fn old_host_cannot_hold_or_run_the_current_worker() {
    let (_, c) = context();
    let p = Projector::default();
    let mut bound = example("evt.bridge.seat.v1", "bound");
    bound["body"]["binding"]
        .as_object_mut()
        .unwrap()
        .remove("host");
    apply(&p, &c, bound, 1).await;
    apply(&p, &c, example("evt.bridge.seat.v1", "held"), 2).await;
    apply(&p, &c, example("evt.bridge.turn.v2", "started"), 3).await;
    let task = get(&c, "task.demo.12").await;
    assert_eq!(task["state"]["for"], "turn");
    assert_eq!(task["workers"][0]["host"], "host-b");
    assert!(task.get("slot").is_none());
    assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "bound");
}

#[tokio::test]
async fn handoff_precedes_the_heartbeat_and_retires_on_tree_removal() {
    let (_, c) = context();
    let p = Projector::default();
    let mut host = example("evt.bridge.host.v1", "host");
    host["body"]["trees"][4]["task"]["issue"] = json!(12);
    host["body"]["trees"][4]["seat"] = json!("seat-a");
    apply(&p, &c, example("evt.bridge.turn.v2", "ended"), 1).await;
    apply(&p, &c, host.clone(), 2).await;
    apply(
        &p,
        &c,
        example("evt.bridge.turn.v2", "failed-round-end-owed"),
        3,
    )
    .await;
    assert_eq!(
        get(&c, "task.demo.12").await["trees"][0]["handoff"]["seq"],
        115923
    );
    apply(&p, &c, example("evt.bridge.host.v1", "probe-failed"), 4).await;
    apply(&p, &c, host, 5).await;
    assert!(
        get(&c, "task.demo.12").await["trees"][0]
            .get("handoff")
            .is_none()
    );
}

#[tokio::test]
async fn partial_issue_edits_only_replace_their_own_cut_marker() {
    let (_, c) = context();
    let p = Projector::default();
    let mut open = example("evt.forge.issue.v1", "opened-with-text");
    open["body"]["cut"] = json!(300000);
    open["body"]["title_cut"] = json!(1200);
    apply(&p, &c, open, 1).await;
    let mut title = example("evt.forge.issue.v1", "edited-with-text");
    let mut body = title.clone();
    title["body"].as_object_mut().unwrap().remove("body");
    body["body"].as_object_mut().unwrap().remove("title");
    apply(&p, &c, title.clone(), 2).await;
    let key = "thread.demo.17";
    let t = get(&c, key).await;
    assert_eq!(t["issue_text"]["cut"], 300000);
    assert!(t["issue_text"].get("title_cut").is_none());
    body["body"]["revision"]["fingerprint"] = json!("b".repeat(64));
    apply(&p, &c, body.clone(), 3).await;
    let t = get(&c, key).await;
    assert_eq!(t["issue_text"]["body"], body["body"]["body"]);
    assert_eq!(t["issue_text"]["revision"], body["body"]["revision"]);
    assert_eq!(t["issue_text"]["title"], title["body"]["title"]);
    assert!(t["issue_text"].get("cut").is_none());
}

#[tokio::test]
async fn a_commit_during_takeover_replays_before_acknowledgement() {
    let (bus, c) = context();
    let a = Projector::default();
    let b = Projector::default();
    let mut label = example("evt.forge.issue.v1", "labelled");
    label["body"]["number"] = json!(2399);
    apply(&a, &c, label, 1).await;
    let gate = bus.gate("put:doc.state.event.00000000000000000002");
    let key = "task.hgl-ai.2399";
    let other = example("evt.forge.pr.v1", "read");
    tokio::join!(
        apply(&a, &c, example("evt.coordinator.decision.v2", "assign"), 2),
        async {
            gate.reached().await;
            assert_eq!(get(&c, key).await["slot"]["seq"], 88010);
            apply(&b, &c, other.clone(), 3).await;
            gate.open();
        }
    );
    assert_eq!(get(&c, key).await["slot"]["seq"], 88010);
    apply(&b, &c, other, 4).await;
    assert_eq!(get(&c, key).await["slot"]["seq"], 88010);
}

fn skip_first() -> Value {
    let mut skip = example("override-record.v1", "skip-done");
    skip["body"]["item"]["id"] = json!("event-1");
    skip["body"]["aside"] = json!("event-1");
    skip
}

#[tokio::test]
async fn unskip_must_apply_before_the_kit_can_report_success() {
    let (bus, c) = context();
    let p = Projector::default();
    let key = "doc.state.task.hgl-ai.2399";
    let m = msg(example("evt.coordinator.decision.v2", "assign"), 1);
    bus.cut(key, 0);
    assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
    apply(&p, &c, skip_first(), 2).await;
    bus.cut(key, 0);
    assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 3).await;
    assert!(c.hub.doc_get(key).await.unwrap().is_none());
    assert_eq!(get(&c, "unit.state").await["aside"][0]["place"]["seq"], 1);
    assert_eq!(p.handle(&c, &m).await, Handled::Done);
    let before = get(&c, key.strip_prefix("doc.state.").unwrap()).await;
    assert_eq!(before["slot"]["seq"], 88010);
    let restarted = Projector::default();
    apply(&restarted, &c, example("evt.forge.pr.v1", "read"), 4).await;
    assert_eq!(get(&c, "task.hgl-ai.2399").await, before);
    let mut unskip = skip_first();
    unskip["body"]["way"] = json!("unskip");
    unskip["body"]["request"] = json!("give-again");
    apply(&restarted, &c, unskip, 5).await;
    assert!(get(&c, "unit.state").await.get("aside").is_none());
    assert_eq!(
        get(&c, "timeline.hgl-ai.2399").await["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn skipped_first_opening_does_not_leak_partial_text() {
    let (bus, c) = context();
    let p = Projector::default();
    bus.cut("doc.state.task.demo.17", 0);
    let m = msg(example("evt.forge.issue.v1", "opened-with-text"), 1);
    assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
    assert!(get(&c, "thread.demo.17").await["issue_text"].is_object());
    apply(&p, &c, skip_first(), 2).await;
    apply(
        &Projector::default(),
        &c,
        example("evt.forge.pr.v1", "read"),
        3,
    )
    .await;
    assert!(get(&c, "thread.demo.17").await.get("issue_text").is_none());
    assert!(
        command::run(
            c.hub.as_ref(),
            &["state".into(), "get".into(), "thread.demo.17".into()]
        )
        .await
        .is_err()
    );
    assert_eq!(p.handle(&c, &m).await, Handled::Done);
    assert!(get(&c, "thread.demo.17").await["issue_text"].is_object());
}

#[tokio::test]
async fn status_lists_kit_aside_even_when_the_index_write_failed() {
    let (bus, c) = context();
    let p = Projector::default();
    let m = msg(example("evt.coordinator.decision.v2", "assign"), 1);
    bus.cut("doc.state.event.00000000000000000001", 0);
    assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
    let skip = skip_first();
    c.hub
        .doc_create(
            "doc.state.aside.event-1",
            json!({"message":m.to_json(),"place":m.place,"skip":skip["body"]["request"]}),
        )
        .await
        .unwrap();
    apply(&p, &c, skip.clone(), 2).await;
    assert_eq!(
        get(&c, "unit.state").await["aside"][0]["message"],
        m.to_json()
    );
    let args = ["status".into()];
    let status = command::run(c.hub.as_ref(), &args).await.unwrap();
    assert!(status.text.contains("event-1"));
    assert_eq!(status.value["aside"][0]["place"]["seq"], 1);
    assert!(!status.value.to_string().contains("coordinator-20261218"));
    assert_eq!(p.handle(&c, &m).await, Handled::Done);
    let mut given = skip;
    given["body"]["way"] = json!("unskip");
    given["body"]["request"] = json!("retry");
    apply(&p, &c, given, 3).await;
    assert_eq!(
        command::run(c.hub.as_ref(), &args).await.unwrap().value["aside"],
        json!([])
    );
}

#[tokio::test]
async fn incomplete_openings_and_edits_backfill_only_missing_text() {
    for edit_first in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut opening = example("evt.forge.issue.v1", "opened-with-text");
        let mut edit = example("evt.forge.issue.v1", "edited-with-text");
        edit["body"].as_object_mut().unwrap().remove("title");
        let first = if edit_first {
            edit.clone()
        } else {
            let mut incomplete = opening.clone();
            incomplete["body"].as_object_mut().unwrap().remove("title");
            incomplete
        };
        apply(&p, &c, first, 1).await;
        let key = "thread.demo.17";
        assert!(get(&c, key).await.get("issue_text").is_none());
        if edit_first {
            opening["body"]["cut"] = json!(300000);
        }
        apply(&p, &c, opening.clone(), 2).await;
        let restored = get(&c, key).await;
        let issue = &restored["issue_text"];
        assert_eq!(issue["title"], opening["body"]["title"]);
        assert_eq!(issue["author"], opening["body"]["author"]);
        if edit_first {
            assert_eq!(issue["body"], edit["body"]["body"]);
            assert_eq!(issue["revision"], edit["body"]["revision"]);
            assert!(issue.get("cut").is_none());
        }
    }
}

#[tokio::test]
async fn turn_cause_supplies_optional_kind_and_undeclared_release_is_inert() {
    let (_, c) = context();
    let p = Projector::default();
    let mut started = example("evt.bridge.turn.v2", "started");
    started["body"]["state"] = json!("released");
    started["body"]["notes"][0]
        .as_object_mut()
        .unwrap()
        .remove("kind");
    apply(&p, &c, started, 1).await;
    let row = get(&c, "task.demo.12").await;
    assert_eq!(row["slot"]["seq"], 115923);
    assert_eq!(row["state"]["name"], "CODING");
    assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "busy");
    for (key, val) in [
        ("seq", json!(23)),
        ("issue", json!(17)),
        ("repo", json!("other")),
        ("kind", json!("review")),
    ] {
        let mut end = example("evt.bridge.turn.v2", "ended");
        end["body"]["trigger"][0][key] = val;
        assert!(
            matches!(p.handle(&c, &msg(end, 2)).await, Handled::Refused(_)),
            "{key}"
        );
    }
    assert!(
        c.hub
            .doc_get("doc.state.event.00000000000000000002")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_comment_on_the_pull_request_names_it_and_one_on_the_issue_does_not() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, ready(18, &"a".repeat(40)), 1).await;
    let on_issue = example("evt.forge.comment.v1", "created-with-text");
    apply(&p, &c, on_issue.clone(), 2).await;
    let mut on_pr = on_issue;
    on_pr["env"]["about"]["pr"] = json!(18);
    on_pr["body"]["number"] = json!(18);
    on_pr["body"]["comment"] = json!(504);
    apply(&p, &c, on_pr, 3).await;
    let review = example("evt.forge.review.v1", "changes-with-text");
    apply(&p, &c, review, 4).await;
    apply(&p, &c, example("evt.forge.comment.v1", "finding"), 5).await;
    let mut edit = example("evt.forge.comment.v1", "edited-reply");
    edit["body"]["comment"] = json!(504);
    apply(&p, &c, edit.clone(), 6).await;

    let thread = get(&c, "thread.demo.17").await;
    let comments = thread["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0]["id"], 501);
    assert!(comments[0].get("pr").is_none());
    assert_eq!(comments[1]["id"], 504);
    assert_eq!(comments[1]["pr"], 18);
    assert_eq!(comments[1]["body"], edit["body"]["body"]);
    // A finding is under its review, which has the number.
    let review = &thread["reviews"][0];
    assert_eq!(review["pr"], 18);
    assert_eq!(review["findings"][0]["id"], 502);
    assert!(review["findings"][0].get("pr").is_none());
}

#[tokio::test]
async fn delayed_first_link_recovers_history_without_moving_the_forge_head() {
    let (_, c) = context();
    let p = Projector::default();
    let review = example("evt.forge.review.v1", "changes-with-text");
    apply(&p, &c, review, 1).await;
    apply(&p, &c, example("evt.forge.comment.v1", "finding"), 2).await;
    let mut push = example("evt.forge.pr.v1", "synchronized");
    push["env"]["about"] = json!({"repo":"demo","pr":18,"head":"b".repeat(40)});
    apply(&p, &c, push, 3).await;
    let a = "a".repeat(40);
    let late = ready(18, &a);
    apply(&p, &c, late.clone(), 4).await;
    assert_eq!(get(&c, "pr.demo.18").await["head"], "b".repeat(40));
    assert_eq!(get(&c, "timeline.demo.17").await["rows"][0]["place"], 1);
    assert_eq!(get(&c, "thread.demo.17").await["reviews"][0]["head"], a);
    assert_eq!(get(&c, "timeline.demo.17").await["rows"][1]["place"], 2);
    assert_eq!(
        get(&c, "thread.demo.17").await["reviews"][0]["findings"][0]["id"],
        502
    );
    assert!(get(&c, "task.demo.17").await.get("waits").is_none());
    let before = picture(&c).await;
    apply(&Projector::default(), &c, late, 4).await;
    assert_eq!(picture(&c).await, before);

    let mut edit = example("evt.forge.comment.v1", "edited-reply");
    edit["body"]["comment"] = json!(502);
    edit["body"]["author"] = json!("other");
    edit["body"]["review"] = json!(99);
    let restarted = Projector::default();
    apply(&restarted, &c, edit.clone(), 5).await;
    let thread = get(&c, "thread.demo.17").await;
    let finding = &thread["reviews"][0]["findings"][0];
    assert_eq!(finding["body"], edit["body"]["body"]);
    assert_eq!(finding["author"], "sam");
    assert_eq!(get(&c, "pr.demo.18").await["head"], "b".repeat(40));
}

#[tokio::test]
async fn a_headless_close_survives_until_reopen_and_a_push_requires_a_head() {
    let (_, c) = context();
    let p = Projector::default();
    let mut event = example("evt.forge.pr.v1", "synchronized");
    event["env"]["about"] = json!({"repo":"demo","pr":18});
    assert!(matches!(
        p.handle(&c, &msg(event.clone(), 1)).await,
        Handled::Refused(_)
    ));
    event["body"] = json!({"kind":"pull-request-closed","closed_at":"2026-12-19T10:00:00Z"});
    apply(&p, &c, event.clone(), 1).await;
    apply(&p, &c, ready(18, &"a".repeat(40)), 2).await;
    let row = get(&c, "task.demo.17").await;
    assert!(row.get("pr").is_none() && row.get("waits").is_none());
    event["body"] = json!({"kind":"pull-request-opened"});
    event["env"]["about"]["head"] = json!("b".repeat(40));
    apply(&p, &c, event, 3).await;
    assert_eq!(get(&c, "task.demo.17").await["pr"]["head"], "b".repeat(40));
}

#[tokio::test]
async fn build_completion_retires_the_old_head_progress() {
    let (_, c) = context();
    let p = Projector::default();
    let done = example("evt.builder.built.v1", "gate-pass-fresh");
    let mut progress = example("evt.builder.progress.v1", "step-starts");
    progress["env"]["about"] = done["env"]["about"].clone();
    progress["env"]["about"]["issue"] = json!(2448);
    progress["env"]["about"]["pr"] = json!(2420);
    progress["body"]["work"]["id"] = done["body"]["id"].clone();
    apply(&p, &c, progress, 1).await;
    let mut push = example("evt.forge.pr.v1", "synchronized");
    push["env"]["about"]["pr"] = json!(2420);
    apply(&p, &c, push.clone(), 2).await;
    let key = "task.hgl-ai.2448";
    assert_eq!(get(&c, key).await["state"]["name"], "BUILDING");
    let mut done = done;
    done["env"]["about"]["pr"] = json!(2420);
    apply(&p, &c, done, 3).await;
    let task = get(&c, key).await;
    assert_eq!(task["pr"]["head"], push["env"]["about"]["head"]);
    assert!(task.get("progress").is_none());
    assert_ne!(task["state"]["name"], "BUILDING");
}

#[tokio::test]
async fn only_the_matching_reviewer_retires_a_review_wait() {
    let (_, c) = context();
    let p = Projector::default();
    let mut note = example("evt.bridge.note.v1", "taken");
    note["env"]["about"] = json!({"repo":"x","issue":7});
    note["body"]["task"] = note["env"]["about"].clone();
    note["body"]["seat"] = json!({"kind":"worker","role":"review","repo":"x","issue":7});
    apply(&p, &c, readied("x", 7), 1).await;
    apply(&p, &c, note, 2).await;
    let mut receipt = example("evt.roles.receipt.v2", "v3-review-final-of-x");
    receipt["body"]["reviewer"]["issue"] = json!(77);
    assert!(matches!(
        p.handle(&c, &msg(receipt.clone(), 3)).await,
        Handled::Refused(_)
    ));
    receipt["body"]["reviewer"]["issue"] = json!(7);
    apply(&p, &c, receipt.clone(), 3).await;
    assert_eq!(get(&c, "task.x.7").await["state"]["for"], "review");
    receipt["body"]["reviewer"]["role"] = json!("review");
    apply(&p, &c, receipt, 4).await;
    assert_eq!(get(&c, "task.x.7").await["state"]["name"], "QUEUED");
}

#[tokio::test]
async fn settling_the_owing_turn_after_rebind_keeps_the_new_binding() {
    let (_, c) = context();
    let p = Projector::default();
    apply_owed(&p, &c).await;
    let mut bound = example("evt.bridge.seat.v1", "bound");
    bound["body"]["host"] = json!("host-a");
    bound["body"]["binding"]["host"] = json!("host-a");
    apply(&p, &c, bound, 2).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "push");
    let seat = get(&c, "seat.worker.impl.demo.12").await;
    apply(&p, &c, example("evt.bridge.turn.v2", "round-end-done"), 3).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "turn");
    assert_eq!(get(&c, "seat.worker.impl.demo.12").await, seat);
}

#[tokio::test]
async fn only_ready_queues_a_task_and_priority_orders_it() {
    let (_, c) = context();
    let p = Projector::default();
    for (seq, (names, priority, queued)) in [
        (vec!["priority"], true, false),
        (vec!["ready"], false, true),
        (vec!["priority", "ready"], true, true),
        (vec!["priority"], true, false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut event = example("evt.forge.issue.v1", "labelled");
        event["body"]["names"] = json!(names);
        let created_at = event["body"]["created_at"].clone();
        apply(&p, &c, event, 1 + seq as u64).await;
        let task = get(&c, "task.hgl-ai.2385").await;
        assert_eq!(task["priority"], priority, "{names:?}");
        let queue = queued.then(|| json!({"priority":priority,"created_at":created_at}));
        assert_eq!(task.get("queue"), queue.as_ref(), "{names:?}");
    }
}

// hgl-ai#4551: a member of a bundle is worked in the bundle.
#[tokio::test]
async fn a_member_of_a_bundle_is_queued_only_without_its_label() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    apply(&p, &c, labelled(&["ready"]), 1).await;
    let queue = get(&c, key).await["queue"].clone();
    assert!(queue.is_object());
    apply(&p, &c, labelled(&["ready", "bundled"]), 2).await;
    assert!(get(&c, key).await.get("queue").is_none());
    apply(&p, &c, labelled(&["ready"]), 3).await;
    assert_eq!(get(&c, key).await["queue"], queue);
}

// hgl-ai#4582: a bundle stands for its members in the queue.
#[tokio::test]
async fn a_bundle_is_marked_in_the_queue() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    apply(&p, &c, labelled(&["ready"]), 1).await;
    let single = get(&c, key).await["queue"].clone();
    assert!(single.is_object());
    assert!(single.get("bundle").is_none());
    let mut bundle = single.clone();
    bundle["bundle"] = json!(true);
    apply(&p, &c, labelled(&["ready", "bundle"]), 2).await;
    assert_eq!(get(&c, key).await["queue"], bundle);
    // With both labels it is a member.
    apply(&p, &c, labelled(&["ready", "bundle", "bundled"]), 3).await;
    assert!(get(&c, key).await.get("queue").is_none());
    apply(&p, &c, labelled(&["ready", "bundle"]), 4).await;
    assert_eq!(get(&c, key).await["queue"], bundle);
    // The label alone queues nothing.
    apply(&p, &c, labelled(&["bundle"]), 5).await;
    assert!(get(&c, key).await.get("queue").is_none());
    apply(&p, &c, labelled(&["ready"]), 6).await;
    assert_eq!(get(&c, key).await["queue"], single);
}

#[tokio::test]
async fn a_member_in_hand_keeps_its_workers() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    apply(&p, &c, labelled(&["ready"]), 1).await;
    apply(&p, &c, example("evt.bridge.seat.v1", "bound"), 2).await;
    let before = get(&c, key).await;
    assert_eq!(before["workers"][0]["host"], "host-b");
    apply(&p, &c, labelled(&["ready", "bundled"]), 3).await;
    let after = get(&c, key).await;
    assert!(after.get("queue").is_none());
    assert_eq!(after["workers"], before["workers"]);
    assert_eq!(after["state"], before["state"]);
}

// hgl-ai#3651: the forge sends no label event when a reopen changes no label.
#[tokio::test]
async fn a_reopened_issue_is_queued_by_the_labels_it_kept() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.hgl-ai.2385";
    let labelled = example("evt.forge.issue.v1", "labelled");
    apply(&p, &c, labelled.clone(), 1).await;
    let queue = get(&c, key).await["queue"].clone();
    assert!(queue.is_object());
    apply(&p, &c, example("evt.forge.issue.v1", "closed"), 2).await;
    assert!(get(&c, key).await.get("queue").is_none());
    apply(&p, &c, example("evt.forge.issue.v1", "opened"), 3).await;
    assert_eq!(get(&c, key).await["queue"], queue);
    // A label event that comes while it is closed counts at the reopen.
    apply(&p, &c, example("evt.forge.issue.v1", "closed"), 4).await;
    let mut claimed = labelled;
    claimed["body"]["names"] = json!(["ready", "claimed"]);
    apply(&p, &c, claimed, 5).await;
    apply(&p, &c, example("evt.forge.issue.v1", "opened"), 6).await;
    assert!(get(&c, key).await.get("queue").is_none());
}

// hgl-ai#3711: the coordinator starts no task whose row has `landed`.
#[tokio::test]
async fn a_landed_issue_that_is_reopened_is_queued_with_no_landing() {
    let landing = || {
        let mut landed = example("evt.lander.landed.v1", "by-rules");
        landed["env"]["about"]["repo"] = json!("hgl-ai");
        landed["env"]["about"]["issue"] = json!(2385);
        landed
    };
    let issue = |name| example("evt.forge.issue.v1", name);
    let key = "task.hgl-ai.2385";
    // The landing and the closure can come in either order. The forge states no
    // closure of an issue that was closed and reopened while its adaptor was away.
    for ends in [
        vec![landing(), issue("closed")],
        vec![issue("closed"), landing()],
        vec![landing()],
    ] {
        let closed = ends.len() == 2;
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, issue("labelled"), 1).await;
        let queue = get(&c, key).await["queue"].clone();
        assert!(queue.is_object());
        for (event, seq) in ends.into_iter().zip(2..) {
            apply(&p, &c, event, seq).await;
        }
        let task = get(&c, key).await;
        assert!(task["landed"].is_object());
        assert_eq!(task.get("closed_at").is_some(), closed);
        assert!(task.get("queue").is_none());
        apply(&p, &c, issue("opened"), 4).await;
        let task = get(&c, key).await;
        assert!(task.get("landed").is_none() && task.get("closed_at").is_none());
        assert_eq!(task["queue"], queue);
        assert_eq!(task["state"]["name"], "QUEUED");
        // The next landing counts as before.
        apply(&p, &c, landing(), 5).await;
        let task = get(&c, key).await;
        assert_eq!(task["landed"]["place"], 5);
        assert!(task.get("queue").is_none());
    }
}

#[tokio::test]
async fn status_orders_queue_by_rules_instant_and_fallback_repo_then_number() {
    use hgl_ai_kit::Hub;
    let (bus, c) = context();
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({"queue_priority":["zed","gamma"]}))
        .await
        .unwrap();
    let p = Projector::default();
    for (seq, (repo, issue, ms)) in [
        ("beta", 10, ""),
        ("alpha", 2, ".500"),
        ("zed", 8, ".500"),
        ("alpha", 11, ".000000"),
        ("alpha", 3, ""),
        ("gamma", 9, ""),
    ]
    .into_iter()
    .enumerate()
    {
        let mut event = example("evt.forge.issue.v1", "labelled");
        event["env"]["about"]["repo"] = json!(repo);
        event["body"]["number"] = json!(issue);
        event["body"]["created_at"] = json!(format!("2026-01-01T10:00:00{ms}Z"));
        apply(&p, &c, event, 1 + seq as u64).await;
    }
    let status = command::run(c.hub.as_ref(), &["status".into()])
        .await
        .unwrap();
    let ids: Vec<_> = status.value["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["issue"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, [8, 9, 3, 11, 10, 2]);
}

#[tokio::test]
async fn refused_retry_after_index_commit_cannot_reinstate_a_slot() {
    let (bus, c) = context();
    let p = Projector::default();
    let m = msg(example("evt.coordinator.decision.v2", "assign"), 1);
    bus.cut("doc.state.task.hgl-ai.2399", 0);
    assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
    apply(&p, &c, skip_first(), 2).await;
    let gate = bus.gate("put:doc.state.event.00000000000000000001");
    let (result, ()) = tokio::join!(p.handle(&c, &m), async {
        gate.reached().await;
        apply(
            &Projector::default(),
            &c,
            example("evt.forge.pr.v1", "read"),
            3,
        )
        .await;
        bus.cut("doc.state.event.writer", 0);
        gate.open();
    });
    assert!(matches!(result, Handled::Stuck(_)));
    let mut refused = skip_first();
    refused["body"]["way"] = json!("unskip");
    refused["body"]["request"] = json!("retry-1");
    refused["body"]["outcome"] = json!("refused");
    refused["body"]["refusal"] = json!("write failed");
    refused["body"].as_object_mut().unwrap().remove("aside");
    apply(&Projector::default(), &c, refused, 4).await;
    apply(
        &Projector::default(),
        &c,
        example("evt.forge.pr.v1", "read"),
        5,
    )
    .await;
    assert_eq!(get(&c, "unit.state").await["aside"][0]["place"]["seq"], 1);
    assert!(
        c.hub
            .doc_get("doc.state.task.hgl-ai.2399")
            .await
            .unwrap()
            .is_none_or(|d| d.value.get("slot").is_none())
    );
    assert_eq!(p.handle(&c, &m).await, Handled::Done);
    apply(
        &Projector::default(),
        &c,
        example("evt.forge.pr.v1", "read"),
        6,
    )
    .await;
    assert_eq!(get(&c, "task.hgl-ai.2399").await["slot"]["seq"], 88010);
}

#[tokio::test]
async fn skipping_only_link_withdraws_earlier_review() {
    let (bus, c) = context();
    let p = Projector::default();
    apply(
        &p,
        &c,
        example("evt.forge.review.v1", "changes-with-text"),
        1,
    )
    .await;
    bus.cut("doc.state.task.demo.17", 0);
    let m = msg(ready(18, &"a".repeat(40)), 2);
    assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
    assert_eq!(get(&c, "thread.demo.17").await["folded"]["id"], "event-1");
    let mut skip = skip_first();
    skip["body"]["item"]["id"] = json!("event-2");
    skip["body"]["aside"] = json!("event-2");
    apply(&p, &c, skip, 3).await;
    apply(
        &Projector::default(),
        &c,
        example("evt.forge.pr.v1", "read"),
        4,
    )
    .await;
    assert!(
        command::run(
            c.hub.as_ref(),
            &["state".into(), "get".into(), "thread.demo.17".into()]
        )
        .await
        .is_err()
    );
    assert!(get(&c, "thread.demo.17").await.get("reviews").is_none());
    assert_eq!(p.handle(&c, &m).await, Handled::Done);
    assert_eq!(get(&c, "thread.demo.17").await["reviews"][0]["id"], 45);
}

#[tokio::test]
async fn missing_index_recovers_the_same_wire_for_each_units_skip() {
    use hgl_ai_kit::Hub;
    let (bus, c) = context();
    let p = Projector::default();
    let m = msg(example("evt.lander.landed.v1", "by-rules"), 1);
    bus.cut("doc.state.event.00000000000000000001", 0);
    assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
    for (unit, seq) in [("state", 2), ("forge", 3)] {
        let mut skip = skip_first();
        skip["env"]["kind"] = json!(format!("evt.{unit}.override"));
        skip["env"]["sender"] = json!(unit);
        skip["body"]["request"] = json!(format!("skip-{unit}"));
        bus.connect(unit)
            .doc_create(
                &format!("doc.{unit}.aside.event-1"),
                json!({"message":m.to_json(),"place":m.place,"skip":skip["body"]["request"]}),
            )
            .await
            .unwrap();
        apply(&p, &c, skip, seq).await;
    }
    for projector in [&p, &Projector::default()] {
        apply(projector, &c, example("evt.forge.pr.v1", "read"), 4).await;
        let status = command::run(c.hub.as_ref(), &["status".into()])
            .await
            .unwrap();
        assert_eq!(status.value["aside"].as_array().unwrap().len(), 2);
        for unit in ["state", "forge"] {
            let row = get(&c, &format!("unit.{unit}")).await;
            assert_eq!(row["aside"][0]["message"], m.to_json());
            assert_eq!(row["aside"][0]["place"]["seq"], 1);
        }
        assert!(
            c.hub
                .doc_get("doc.state.task.hgl-ai.1007")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn unknown_trigger_sequence_is_never_a_note_place() {
    let (_, c) = context();
    let mut end = example("evt.bridge.turn.v2", "ended");
    end["body"]["notes"][0]
        .as_object_mut()
        .unwrap()
        .remove("seq");
    end["body"]["trigger"][0]["seq"] = json!(0);
    for _ in 0..2 {
        apply(&Projector::default(), &c, end.clone(), 1).await;
        let row = get(&c, "task.demo.12").await;
        assert!(row.get("slot").is_none() && row.get("last").is_none());
    }
}

#[tokio::test]
async fn coalesced_cause_supplies_the_unique_missing_note_place() {
    let (_, c) = context();
    let mut start = example("evt.bridge.turn.v2", "started");
    start["body"]["notes"][0]
        .as_object_mut()
        .unwrap()
        .remove("seq");
    start["body"]["notes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"second","kind":"sendback","seq":115924,"from":"coordinator"}));
    apply(&Projector::default(), &c, start, 1).await;
    let row = get(&c, "task.demo.12").await;
    assert_eq!(row["slot"]["seq"], 115923);
    assert_eq!(row["state"]["name"], "FIXING");
    assert_eq!(row["pending"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn reviewer_with_underscore_matches_the_same_raw_name_only() {
    let (_, c) = context();
    let p = Projector::default();
    let mut review = decision("review", 115924);
    review["body"]["to"] = json!("rev_a");
    let mut receipt = example("evt.roles.receipt.v2", "findings");
    review["env"]["about"] = receipt["env"]["about"].clone();
    apply(&p, &c, readied("demo", 12), 1).await;
    apply(&p, &c, review, 2).await;
    receipt["body"]["reviewer"] = json!("rev_5fa");
    apply(&p, &c, receipt.clone(), 3).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "review");
    receipt["body"]["reviewer"] = json!("rev_a");
    apply(&p, &c, receipt, 4).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "QUEUED");
}

#[tokio::test]
async fn issue_edits_cannot_rewrite_opening_author() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.issue.v1", "opened-with-text"), 1).await;
    let mut edit = example("evt.forge.issue.v1", "edited-with-text");
    edit["body"]["author"] = json!("other");
    let mut metadata = edit.clone();
    metadata["body"].as_object_mut().unwrap().remove("body");
    metadata["body"].as_object_mut().unwrap().remove("title");
    apply(&p, &c, metadata, 2).await;
    assert_eq!(
        get(&c, "thread.demo.17").await["issue_text"]["author"],
        "alex"
    );
    apply(&p, &c, edit, 3).await;
    assert_eq!(
        get(&c, "thread.demo.17").await["issue_text"]["author"],
        "alex"
    );
}

#[tokio::test]
async fn replay_between_retry_and_record_uses_the_kits_attempt_outcome() {
    for given in [false, true] {
        let (bus, c) = context();
        let p = Projector::default();
        let m = msg(example("evt.coordinator.decision.v2", "assign"), 1);
        let key = "doc.state.task.hgl-ai.2399";
        bus.cut(key, 0);
        assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
        let skip = skip_first();
        let mut aside = json!({"message":m.to_json(),"place":m.place,"skip":skip["body"]["request"],
            "unskip":{"request":"give-again","attempt":"one","until":"20261220T110000Z"}});
        let name = "doc.state.aside.event-1";
        let rev = c.hub.doc_create(name, aside.clone()).await.unwrap();
        apply(&p, &c, skip, 2).await;
        assert_eq!(p.handle(&c, &m).await, Handled::Done);
        if given {
            aside["unskip"]["given"] = json!(true);
        } else {
            aside["unskip"]["refused"] = json!("could not commit");
        }
        c.hub.doc_update(name, aside, rev).await.unwrap();
        apply(
            &Projector::default(),
            &c,
            example("evt.forge.pr.v1", "read"),
            3,
        )
        .await;
        let row = c.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(row.value["slot"]["seq"] == 88010, given);
    }
}

#[path = "support/requests.rs"]
mod requests;
mod support;

#[tokio::test]
async fn unit_history_keeps_large_skips_in_parts() {
    let (_, c) = context();
    support::large_skips(&c).await;
}

#[tokio::test]
async fn a_note_can_start_the_next_turn_at_an_owed_head() {
    let (_, c) = context();
    let p = Projector::default();
    apply_owed(&p, &c).await;
    let done = example("evt.bridge.turn.v2", "round-end-done");
    let mut start = example("evt.bridge.turn.v2", "started");
    start["body"]["from_turn"] = done["body"]["from_turn"].clone();
    start["body"]["start_head"] = done["body"]["end_head"].clone();
    start["body"]["notes"][0]["kind"] = json!("sendback");
    start["body"]["note"]["kind"] = json!("sendback");
    apply(&p, &c, start, 2).await;
    apply(&p, &c, done, 3).await;
    let task = get(&c, "task.demo.12").await;
    assert_eq!(task["state"]["name"], "FIXING");
    assert_eq!(task["slot"]["seq"], 115923);
    assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "busy");
}

#[tokio::test]
async fn coalesced_triggers_resolve_together_in_either_order() {
    for reverse in [false, true] {
        let (_, c) = context();
        let mut end = example("evt.bridge.turn.v2", "ended");
        end["body"]["notes"] = json!([{"id":"first","kind":"assign"},{"id":"second"}]);
        let mut second = end["body"]["trigger"][0].clone();
        second["seq"] = json!(115924);
        second["kind"] = json!("sendback");
        let triggers = end["body"]["trigger"].as_array_mut().unwrap();
        triggers.push(second);
        if reverse {
            triggers.reverse();
        }
        apply(&Projector::default(), &c, end, 1).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["slot"]["seq"], 115923);
        assert_eq!(task["pending"][1]["seq"], 115924);
    }
}

#[tokio::test]
async fn id_only_admission_and_decision_share_retirement_in_either_order() {
    for reverse in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let restart = example("evt.bridge.turn.v2", "failed-restart");
        let mut close = decision("closed", 115925);
        close["env"]["about"]["issue"] = json!(17);
        close["body"]["to"] = json!("all");
        let mut sendback = example(
            "evt.coordinator.decision.v2",
            "v3-sendback-to-a-bound-worker",
        );
        sendback["env"]["about"] = restart["env"]["about"].clone();
        sendback["body"]["worker"] = restart["body"]["seat"].clone();
        sendback["body"]["note"]["id"] = restart["body"]["notes"][1]["id"].clone();
        sendback["body"]["note"]["seq"] = json!(115924);
        let (first, last) = if reverse {
            (sendback, restart)
        } else {
            (restart, sendback)
        };
        apply(&p, &c, first, 1).await;
        apply(&p, &c, close, 2).await;
        for projector in [&p, &Projector::default()] {
            apply(projector, &c, last.clone(), 3).await;
            let task = get(&c, "task.demo.17").await;
            assert_eq!(task["state"]["name"], "DONE");
            assert!(task.get("slot").is_none());
            assert!(
                !task["ended_early"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!(115924)))
            );
        }
        apply(
            &p,
            &c,
            {
                let mut d = decision("sendback", 115926);
                d["env"]["about"]["issue"] = json!(17);
                d
            },
            4,
        )
        .await;
        assert_eq!(get(&c, "task.demo.17").await["slot"]["seq"], 115926);
    }
}

#[tokio::test]
async fn debt_settlement_cannot_release_a_held_seat() {
    let (_, c) = context();
    let p = Projector::default();
    apply_owed(&p, &c).await;
    apply(&p, &c, example("evt.bridge.seat.v1", "held"), 2).await;
    let seat = get(&c, "seat.worker.impl.demo.12").await;
    let done = example("evt.bridge.turn.v2", "round-end-done");
    let mut wrong = done.clone();
    wrong["body"]["from_turn"] = json!("wrong-end");
    for (seq, event) in [(3, wrong), (4, done)] {
        apply(&p, &c, event, seq).await;
        assert_eq!(get(&c, "seat.worker.impl.demo.12").await, seat);
    }
}

#[tokio::test]
async fn topic_opened_before_control_retains_its_first_observation() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let p = Projector::default();
    let mut topic = example("evt.bridge.seat.v1", "idle");
    topic["body"]["role"] = json!("designer");
    topic["body"]["seat"] = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    let mut control = topic.clone();
    control["body"]["seat"] = json!({"kind":"control","name":"designer"});
    control["body"].as_object_mut().unwrap().remove("task");
    apply(&p, &c, topic.clone(), 1).await;
    let first = get(&c, "event.00000000000000000001").await["at"].clone();
    clock.advance(chrono::Duration::minutes(1));
    apply(&p, &c, topic, 2).await;
    for projector in [&p, &Projector::default()] {
        apply(projector, &c, control.clone(), 3).await;
        let seat = get(&c, "seat.control.designer").await;
        assert_eq!(
            seat["topics"],
            json!([{"task":{"repo":"demo","issue":12},"since":first}])
        );
    }
}

const DEPUTY: &str = "seat.control.deputy";

fn deputy_seat(state: &str) -> Value {
    let mut v = example("evt.bridge.seat.v1", "idle-deputy");
    v["body"]["state"] = json!(state);
    v
}

/// The reading of the deputy's login, with one full window.
fn deputy_login(resets_at: &str) -> Value {
    let mut v = example("evt.bridge.account.v1", "spent");
    v["env"]["time"] = json!("20261223T160200Z");
    v["body"]["login"] = json!("claude-b");
    v["body"]["buckets"][0]["resets_at"] = json!(resets_at);
    v["body"]["exhaustion"][0]["resets_at"] = json!(resets_at);
    v
}

#[tokio::test]
async fn the_deputys_turn_is_shown_from_its_start_to_its_end() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.bridge.turn.v2", "started-deputy"), 1).await;
    let busy = get(&c, DEPUTY).await;
    assert_eq!(busy["parts"], json!({"kind":"control","name":"deputy"}));
    assert_eq!(busy["role"], "deputy");
    assert_eq!(busy["model"], "model-b");
    assert_eq!(busy["state"], "busy");
    assert_eq!(busy["turn"]["started_at"], "20261223T160000Z");

    apply(&p, &c, example("evt.bridge.turn.v2", "ended-deputy"), 2).await;
    let ended = get(&c, DEPUTY).await;
    assert_eq!(ended["state"], "idle");
    assert!(ended.get("turn").is_none());

    let idle = deputy_seat("idle");
    apply(&p, &c, idle.clone(), 3).await;
    let seat = get(&c, DEPUTY).await;
    assert_eq!(seat["state"], "idle");
    assert_eq!(seat["activity"], idle["body"]["activity"]);
    assert!(seat.get("waits").is_none());

    // Status lists the seat with its host. No task has a row by it.
    let status = command::run(c.hub.as_ref(), &["status".into()])
        .await
        .unwrap();
    assert_eq!(status.value["seats"][0]["role"], "deputy");
    assert_eq!(status.value["seats"][0]["host"], "host-a");
    for key in picture(&c).await.keys() {
        assert!(!key.starts_with("doc.state.task."), "{key}");
        assert!(!key.starts_with("doc.state.timeline."), "{key}");
    }
}

#[tokio::test]
async fn the_deputys_wait_for_an_account_names_it_and_the_known_time() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let p = Projector::default();
    apply(&p, &c, deputy_seat("limited"), 1).await;
    let first = get(&c, DEPUTY).await;
    assert_eq!(first["state"], "limited");
    assert_eq!(first["waits"]["on"], "seat");
    assert_eq!(first["waits"]["detail"], "account claude-b");

    // Another host's login of that name says nothing of this one.
    clock.advance(chrono::Duration::minutes(1));
    let mut other = deputy_login("20261223T170000Z");
    other["env"]["sender"] = json!("bridge.host-b");
    other["body"]["host"] = json!("host-b");
    apply(&p, &c, other, 2).await;
    assert_eq!(get(&c, DEPUTY).await, first);

    apply(&p, &c, deputy_login("20261223T190000Z"), 3).await;
    let timed = json!({
        "on":"seat",
        "since":first["waits"]["since"],
        "detail":"account claude-b: all 5h is spent, resets at 20261223T190000Z",
    });
    assert_eq!(get(&c, DEPUTY).await["waits"], timed);
    // The next beat keeps the time and the start, also after a restart.
    apply(&p, &c, deputy_seat("limited"), 4).await;
    assert_eq!(get(&c, DEPUTY).await["waits"], timed);
    let p = Projector::default();
    apply(&p, &c, deputy_seat("limited"), 5).await;
    assert_eq!(get(&c, DEPUTY).await["waits"], timed);

    apply(&p, &c, example("evt.bridge.turn.v2", "started-deputy"), 6).await;
    assert!(get(&c, DEPUTY).await.get("waits").is_none());
    // A reading alone starts no wait.
    apply(&p, &c, deputy_login("20261223T200000Z"), 7).await;
    assert!(get(&c, DEPUTY).await.get("waits").is_none());
}

#[tokio::test]
async fn a_wait_for_an_account_names_the_fullest_window_and_its_reset() {
    let window = |scope: &str, window: &str, used: f64, resets_at: Option<&str>| {
        let mut v = json!({"scope":scope,"window":window,"used_pct":used});
        if let Some(at) = resets_at {
            v["resets_at"] = json!(at);
        }
        v
    };
    let soon = Some("20261223T190000Z");
    let late = Some("20261226T090000Z");
    let past = Some("20261223T150000Z");
    for (buckets, detail) in [
        // The bridge can stop a seat at a limit of the rules, below 100%.
        (
            vec![
                window("all", "5h", 20.0, soon),
                window("all", "week", 95.5, late),
            ],
            "account claude-b: all week is 95.5% used, resets at 20261226T090000Z",
        ),
        // The time is the named window's own, not the end of the wait.
        (
            vec![
                window("all", "5h", 100.0, soon),
                window("all", "week", 95.0, late),
            ],
            "account claude-b: all 5h is spent, resets at 20261223T190000Z",
        ),
        (
            vec![
                window("all", "5h", 100.0, soon),
                window("model-b", "week", 100.0, late),
            ],
            "account claude-b: model-b week is spent, resets at 20261226T090000Z",
        ),
        (
            vec![
                window("all", "5h", 100.0, soon),
                window("model-b", "week", 100.0, None),
            ],
            "account claude-b: model-b week is spent, reset not known",
        ),
        // Another model's window does not bar the seat.
        (
            vec![
                window("all", "5h", 40.0, soon),
                window("model-c", "week", 100.0, late),
            ],
            "account claude-b: all 5h is 40% used, resets at 20261223T190000Z",
        ),
        // A window whose reset has passed is over.
        (vec![window("all", "5h", 100.0, past)], "account claude-b"),
    ] {
        let mut reading = deputy_login("20261223T190000Z");
        let body = reading["body"].as_object_mut().unwrap();
        body.remove("exhaustion");
        body["buckets"] = json!(buckets);
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, reading, 1).await;
        apply(&p, &c, deputy_seat("limited"), 2).await;
        assert_eq!(get(&c, DEPUTY).await["waits"]["detail"], detail);
    }
    // A spent window keeps its reset when a newer figure of it has none.
    let mut reading = deputy_login("20261223T190000Z");
    reading["body"]["buckets"] = json!([window("all", "5h", 3.0, None)]);
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, reading, 1).await;
    apply(&p, &c, deputy_seat("limited"), 2).await;
    assert_eq!(
        get(&c, DEPUTY).await["waits"]["detail"],
        "account claude-b: all 5h is spent, resets at 20261223T190000Z"
    );
}

#[tokio::test]
async fn the_deputys_hold_replaces_its_wait_for_an_account() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, deputy_seat("limited"), 1).await;
    let mut held = deputy_seat("held");
    held["body"]["held"] = json!({"id":4,"reason":"restart host-a","queued":1,"rules":81});
    apply(&p, &c, held, 2).await;
    apply(&p, &c, deputy_login("20261223T190000Z"), 3).await;
    let seat = get(&c, DEPUTY).await;
    assert_eq!(seat["held"]["id"], 4);
    assert_eq!(seat["waits"]["on"], "hold");
    assert_eq!(seat["waits"]["detail"], "restart host-a");
    apply(&p, &c, deputy_seat("idle"), 4).await;
    let seat = get(&c, DEPUTY).await;
    assert!(seat.get("waits").is_none() && seat.get("held").is_none());
}

#[tokio::test]
async fn ambiguous_cause_cannot_claim_an_arbitrary_note() {
    let (_, c) = context();
    let mut start = example("evt.bridge.turn.v2", "started");
    start["body"]["notes"] = json!([{"id":"first"},{"id":"second"}]);
    assert!(matches!(
        Projector::default().handle(&c, &msg(start, 1)).await,
        Handled::Refused(_)
    ));
    assert!(c.hub.doc_keys("doc.state.event.").await.unwrap().is_empty());
}

#[tokio::test]
async fn equal_start_time_does_not_allow_another_turn_to_clear_the_seat() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.bridge.turn.v2", "started"), 1).await;
    let end = example("evt.bridge.turn.v2", "ended");
    let mut other = end.clone();
    other["body"]["id"] = json!("20261219T083000Z-host-a-impl-demo-12-1-2");
    apply(&p, &c, other, 2).await;
    let key = "seat.worker.impl.demo.12";
    assert_eq!(get(&c, key).await["state"], "busy");
    apply(&p, &c, end, 3).await;
    assert_eq!(get(&c, key).await["state"], "idle");
}

#[tokio::test]
async fn override_parts_count_encoded_bytes_and_preserve_order() {
    let (_, c) = context();
    let p = Projector::default();
    for seq in 1..=2 {
        let mut v = example("override-record.v1", "merge-done");
        v["body"]["reason"] = json!("\n".repeat(300_000));
        v["body"]["request"] = json!(format!("request-{seq}"));
        apply(&p, &c, v, seq).await;
    }
    let first = get(&c, "unit.lander").await;
    assert_eq!(first["parts"], 2);
    let second = get(&c, "unit.lander.2").await;
    for (seq, part) in [(1, first), (2, second)] {
        assert_eq!(part["overrides"][0]["place"]["seq"], seq);
        assert_eq!(
            part["overrides"][0]["reason"].as_str().unwrap().len(),
            300_000
        );
    }
}

#[tokio::test]
async fn coalesced_end_uses_admitted_ids_after_restart() {
    for restart in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut start = example("evt.bridge.turn.v2", "started");
        start["body"]["notes"] = json!([
            {"id":"first","kind":"assign","seq":115923,"from":"coordinator"},
            {"id":"second","kind":"sendback","seq":115924,"from":"coordinator"}
        ]);
        apply(&p, &c, start, 1).await;
        let key = "task.demo.12";
        assert_eq!(get(&c, key).await["state"]["name"], "FIXING");
        let mut end = example("evt.bridge.turn.v2", "ended");
        end["body"]["notes"] = json!([{"id":"first"},{"id":"second"}]);
        let mut second = end["body"]["trigger"][0].clone();
        second["seq"] = json!(115924);
        second["kind"] = json!("sendback");
        let triggers = end["body"]["trigger"].as_array_mut().unwrap();
        triggers.push(second);
        if restart {
            triggers.reverse();
        }
        let fresh = Projector::default();
        apply(if restart { &fresh } else { &p }, &c, end.clone(), 2).await;
        let task = get(&c, key).await;
        assert_ne!(task["state"]["name"], "FIXING");
        assert_eq!(task["last"]["at"], "20261219T082900Z");
        assert_eq!(task["last"]["seq"], 115924);
        assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "idle");
        let before = picture(&c).await;
        apply(&Projector::default(), &c, end, 2).await;
        assert_eq!(picture(&c).await, before);
    }
}

#[tokio::test]
async fn oversized_rebuild_does_not_repair_before_recording() {
    let (_, c) = context();
    support::oversized_rebuild(&c).await;
}

#[tokio::test]
async fn status_lists_bounded_override_summaries_in_stream_order() {
    let (_, c) = context();
    let p = Projector::default();
    for seq in 1..=3 {
        let mut v = example("override-record.v1", "merge-done");
        if seq == 2 {
            v["env"]["kind"] = json!("evt.forge.override");
            v["env"]["sender"] = json!("forge");
        }
        v["body"]["reason"] = json!("x".repeat(600_000));
        v["body"]["request"] = json!(format!("request-{seq}"));
        v["body"]["item"]["extra"] = json!("never-print-this");
        apply(&p, &c, v, seq).await;
    }
    let status = command::run(c.hub.as_ref(), &["status".into()])
        .await
        .unwrap();
    let summaries = status.value["overrides"].as_array().unwrap();
    assert_eq!(summaries.len(), 3);
    let mut offset = 0;
    for (index, row) in summaries.iter().enumerate() {
        let request = format!("request-{}", index + 1);
        assert_eq!(row["request"], request);
        assert_eq!(row["way"], "merge");
        assert_eq!(row["outcome"], "done");
        assert_eq!(row["unit"], if index == 1 { "forge" } else { "lander" });
        offset += status.text[offset..].find(&request).unwrap() + request.len();
    }
    assert!(!status.value.to_string().contains("never-print-this"));
    assert!(status.text.len() < 4096 && status.value.to_string().len() < 4096);
}

#[tokio::test]
async fn interrupted_unskip_cannot_mix_unit_parts_at_the_same_last_place() {
    let (bus, c) = context();
    let p = Projector::default();
    let key = "doc.state.unit.lander";
    let mut retry = None;
    for seq in [1, 4, 6] {
        let mut turn = example("evt.bridge.turn.v2", "ended");
        turn["body"]["thinking"] =
            json!({"kind":"full","runtime":"claude","text":"x".repeat(600_000)});
        apply(&p, &c, turn, seq).await;
        let mut skip = skip_first();
        skip["env"]["kind"] = json!("evt.lander.override");
        skip["env"]["sender"] = json!("lander");
        skip["body"]["request"] = json!(format!("skip-{seq}"));
        skip["body"]["item"]["id"] = json!(format!("event-{seq}"));
        skip["body"]["aside"] = skip["body"]["item"]["id"].clone();
        if seq == 1 {
            let m = msg(skip, 2);
            bus.cut(key, 0);
            assert!(matches!(p.handle(&c, &m).await, Handled::Stuck(_)));
            retry = Some(m);
            let mut aside = skip_first();
            aside["body"]["item"]["id"] = json!("event-2");
            aside["body"]["aside"] = json!("event-2");
            apply(&p, &c, aside, 3).await;
        } else {
            apply(&p, &c, skip, seq + 1).await;
        }
    }
    let places = |v: &Value| {
        v["aside"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["unit"] == "lander")
            .map(|a| a["place"]["seq"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let args = ["status".into()];
    assert_eq!(
        places(&command::run(c.hub.as_ref(), &args).await.unwrap().value),
        [4, 6]
    );
    let retry = retry.unwrap();
    bus.cut(key, 0);
    assert!(matches!(p.handle(&c, &retry).await, Handled::Stuck(_)));
    assert_eq!(
        get(&c, "unit.lander").await["folded"],
        get(&c, "unit.lander.2").await["folded"]
    );
    let why = command::run(c.hub.as_ref(), &args).await.unwrap_err();
    let way = "`hgl-ai state override rebuild unit.lander ";
    assert!(why.to_string().contains(way), "{why}");
    assert!(
        command::run(c.hub.as_ref(), &["get".into(), "unit.lander.2".into()])
            .await
            .is_err()
    );
    assert_eq!(p.handle(&c, &retry).await, Handled::Done);
    assert_eq!(
        places(&command::run(c.hub.as_ref(), &args).await.unwrap().value),
        [1, 4, 6]
    );
    let id = get(&c, "unit.lander").await["set_id"].clone();
    assert!(id.is_string());
    assert_eq!(Projector::default().handle(&c, &retry).await, Handled::Done);
    assert_eq!(get(&c, "unit.lander.2").await["set_id"], id);
}

#[tokio::test]
async fn rebuild_counts_the_event_envelope_even_when_the_record_fits() {
    use hgl_ai_kit::{WayOutcome, hub::nats::MAX_MESSAGE_BYTES};
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 1).await;
    let req = msg(example("override.state.v1", "rebuild"), 2);
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    let key = "doc.state.pr.hgl-ai.2410";
    let d = c.hub.doc_get(key).await.unwrap().unwrap();
    // Leave 32 bytes for the envelope. KV and the bare body both fit.
    let mut record = req.body.clone();
    record["request"] = json!(req.env.id);
    record["by"] = json!(req.env.sender);
    record["outcome"] = json!("done");
    record["before"] = json!({"damaged":""});
    record["after"] = d.value;
    record["revision"] = json!(u64::MAX);
    let pad = MAX_MESSAGE_BYTES - 32 - serde_json::to_vec(&record).unwrap().len();
    let rev = c
        .hub
        .doc_update(key, json!({"damaged":"x".repeat(pad)}), d.revision)
        .await
        .unwrap();
    assert!(matches!(p.way(&c,&req,&ov).await,WayOutcome::Refused(s) if s.contains("event limit")));
    assert_eq!(c.hub.doc_get(key).await.unwrap().unwrap().revision, rev);
}

#[tokio::test]
async fn restart_after_repair_records_the_original_change_once() {
    for (size, cut_completion) in [(600_000, false), (100, false), (100, true)] {
        let (bus, c) = context();
        let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        let mut merge = example("override-record.v1", "merge-done");
        merge["body"]["reason"] = json!("x".repeat(size));
        let place = bus.inject("evt.lander.override", serde_json::to_vec(&merge).unwrap());
        service
            .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
            .await;
        let key = "doc.state.unit.lander";
        let original = c.hub.doc_get(key).await.unwrap().unwrap();
        let damage = json!({"damaged":true});
        let broken = c
            .hub
            .doc_update(key, damage.clone(), original.revision)
            .await
            .unwrap();
        let mut req = example("override.state.v1", "rebuild");
        req["body"]["item"]["id"] = json!(key);
        let id = req["env"]["id"].as_str().unwrap();
        let record = format!("doc.state.override.{id}");
        if cut_completion {
            bus.cut(&format!("doc.state.rebuild.{id}"), 1);
        }
        bus.cut(&record, 0);
        let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
        assert!(
            service
                .join()
                .await
                .unwrap_err()
                .to_string()
                .contains(&record)
        );
        let repaired = c.hub.doc_get(key).await.unwrap().unwrap();
        assert!(repaired.revision > broken && repaired.value == original.value);
        assert!(c.hub.doc_get(&record).await.unwrap().is_none());

        let mut restarted = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        bus.redeliver(&request);
        restarted.wait(|s| s.settled.contains(&request)).await;
        restarted.stop().await.unwrap();
        let saved = c.hub.doc_get(&record).await.unwrap().unwrap().value;
        assert_eq!(saved["outcome"], "done", "{}", saved["refusal"]);
        assert!(saved["before"] == damage);
        assert!(saved["after"] == original.value);
        assert_eq!(saved["revision"], repaired.revision.0);
        assert_eq!(
            c.hub.doc_get(key).await.unwrap().unwrap().revision,
            repaired.revision
        );
        let events: Vec<_> = bus
            .stored()
            .into_iter()
            .filter(|s| s.subject == "evt.state.override")
            .collect();
        assert_eq!(events.len(), 1);
        assert!(events[0].decode().unwrap().body == saved);
    }
}

fn inbox_turn(phase: &str) -> Value {
    let mut v = example("evt.bridge.turn.v2", phase);
    let env = v["env"].as_object_mut().unwrap();
    env.remove("about");
    env.insert("seat".into(), json!("controller"));
    env.insert("role".into(), json!("controller"));
    let b = &mut v["body"];
    for key in [
        "task",
        "binding",
        "start_head",
        "end_head",
        "forge_has",
        "account",
    ] {
        b.as_object_mut().unwrap().remove(key);
    }
    b["role"] = json!("controller");
    b["seat"] = json!({"kind":"control","name":"controller"});
    b["target"] = json!({"kind":"inbox"});
    b["can_write"] = json!(false);
    let from = json!({"kind":"control","name":"designer"});
    if phase == "started" {
        b["note"] = json!({"seq":115923,"kind":"note","from":from});
        b["notes"] = json!([
            {"id":"first","seq":115923,"kind":"note","from":from},
            {"id":"second","seq":115924,"kind":"note","from":from}
        ]);
    } else {
        b["notes"] = json!([{"id":"first"},{"id":"second"}]);
        b["trigger"] = json!([115924, 115923].map(
            |seq| json!({"seq":seq,"delivery":1,"kind":"note","from":from,
            "to":b["seat"],"at":"20261219T082900Z","preview":"inbox"})
        ));
    }
    v
}

#[tokio::test]
async fn taskless_end_uses_the_matching_seat_and_turn_after_restart() {
    for cold in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, inbox_turn("started"), 1).await;
        let key = "seat.control.controller";
        assert_eq!(get(&c, key).await["state"], "busy");
        for wrong in ["seat", "turn"] {
            let mut end = inbox_turn("ended");
            if wrong == "turn" {
                end["body"]["id"] = json!("20261219T083000Z-another");
            } else {
                end["body"]["seat"]["name"] = json!("architect");
                end["body"]["role"] = json!("architect");
                end["env"]["seat"] = json!("architect");
                end["env"]["role"] = json!("architect");
                for trigger in end["body"]["trigger"].as_array_mut().unwrap() {
                    trigger["to"]["name"] = json!("architect");
                }
            }
            assert!(matches!(
                p.handle(&c, &msg(end, 2)).await,
                Handled::Refused(_)
            ));
        }
        let restarted = Projector::default();
        let end = inbox_turn("ended");
        apply(if cold { &restarted } else { &p }, &c, end.clone(), 2).await;
        assert_eq!(get(&c, key).await["state"], "idle");
        apply(&Projector::default(), &c, end, 2).await;
        assert_eq!(get(&c, key).await["state"], "idle");
    }
}

fn architect_distil_start() -> Value {
    let mut first = inbox_turn("started");
    first["env"]["v"] = json!(3);
    first["env"]["seat"] = json!("architect");
    first["env"]["role"] = json!("architect");
    first["body"]["role"] = json!("architect");
    first["body"]["seat"] = json!({"kind":"control","name":"architect"});
    first["body"]["note"]["kind"] = json!("distil");
    for note in first["body"]["notes"].as_array_mut().unwrap() {
        note["kind"] = json!("distil");
    }
    first
}

async fn fail_distil_turn(p: &Projector, c: &Ctx, start: &Value, mut place: u64) {
    for note in start["body"]["notes"].as_array().unwrap() {
        let mut notice = example("evt.bridge.note.v1", "ended-turn");
        notice["env"].as_object_mut().unwrap().remove("about");
        notice["body"] = json!({
            "note":note["id"], "kind":"note.distil", "sender":"designer",
            "seat":start["body"]["seat"], "state":"ended", "end":"turn", "turn":start["body"]["id"]
        });
        apply(p, c, notice, place).await;
        place += 1;
    }
    apply(p, c, start.clone(), place).await;
    let mut failed = start.clone();
    failed["body"]["phase"] = json!("failed");
    failed["body"]["outcome"] = json!("failed");
    failed["body"]["ending"] = json!({"kind":"crashed","exit":1});
    failed["body"]["ended_at"] = start["body"]["started_at"].clone();
    apply(p, c, failed, place + 1).await;
}

#[tokio::test]
async fn taskless_distil_retry_restores_the_seat_after_restart() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "seat.control.architect";
    let first = architect_distil_start();
    fail_distil_turn(&p, &c, &first, 1).await;
    assert_eq!(get(&c, key).await["state"], "idle");
    drop(p);

    let restarted = Projector::default();
    let mut retry = first;
    retry["body"]["id"] = json!("20261219T083200Z-host-a-architect-2");
    retry["body"]["started_at"] = json!("20261219T083200Z");
    let mut clean = retry.clone();
    clean["body"]["phase"] = json!("ended");
    clean["body"]["outcome"] = json!("clean");
    clean["body"]["ended_at"] = json!("20261219T083300Z");
    clean["body"]["duration_ms"] = json!(60_000);

    assert!(matches!(
        restarted.handle(&c, &msg(clean.clone(), 5)).await,
        Handled::Refused(_)
    ));
    apply(&restarted, &c, retry.clone(), 5).await;
    let busy = get(&c, key).await;
    assert_eq!(busy["state"], "busy");
    assert_eq!(busy["turn"]["started_at"], retry["body"]["started_at"]);
    apply(&restarted, &c, clean.clone(), 6).await;
    assert_eq!(get(&c, key).await["state"], "idle");

    let replay = Projector::default();
    apply(&replay, &c, retry.clone(), 5).await;
    assert_eq!(get(&c, key).await["state"], "idle");
    apply(&replay, &c, clean, 6).await;
    assert_eq!(get(&c, key).await["state"], "idle");
    retry["body"]["id"] = json!("20261219T083400Z-host-a-architect-3");
    retry["body"]["started_at"] = json!("20261219T083400Z");
    assert!(matches!(
        replay.handle(&c, &msg(retry, 7)).await,
        Handled::Refused(_)
    ));
}

#[tokio::test]
async fn taskless_distil_retry_takes_a_subset_of_one_failed_turn() {
    let (_, c) = context();
    let p = Projector::default();
    let first = architect_distil_start();
    fail_distil_turn(&p, &c, &first, 1).await;
    let mut other = first.clone();
    other["body"]["id"] = json!("20261219T083100Z-host-a-architect-2");
    other["body"]["started_at"] = json!("20261219T083100Z");
    other["body"]["note"]["seq"] = json!(115925);
    other["body"]["notes"][0]["id"] = json!("other-first");
    other["body"]["notes"][0]["seq"] = json!(115925);
    other["body"]["notes"][1]["id"] = json!("other-second");
    other["body"]["notes"][1]["seq"] = json!(115926);
    fail_distil_turn(&p, &c, &other, 5).await;

    let mut retry = first;
    retry["body"]["id"] = json!("20261219T083200Z-host-a-architect-3");
    retry["body"]["started_at"] = json!("20261219T083200Z");
    let mut fresh = other["body"]["notes"][0].clone();
    fresh["id"] = json!("fresh");
    fresh["seq"] = json!(115927);
    for companion in [other["body"]["notes"][0].clone(), fresh] {
        let mut mixed = retry.clone();
        mixed["body"]["notes"][1] = companion;
        assert!(matches!(
            p.handle(&c, &msg(mixed, 9)).await,
            Handled::Refused(_)
        ));
    }
    retry["body"]["notes"].as_array_mut().unwrap().truncate(1);
    apply(&p, &c, retry, 9).await;
}

#[tokio::test]
async fn restart_between_inbox_start_and_end_recovers_the_admissions() {
    let (bus, c) = context();
    for phase in ["started", "ended"] {
        let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        let bytes = serde_json::to_vec(&inbox_turn(phase)).unwrap();
        let place = bus.inject("evt.bridge.turn", bytes);
        let status = service
            .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(p, _, _)| p == &place))
            .await;
        assert!(
            status
                .handled
                .iter()
                .any(|(p, _, h)| p == &place && h == &Handled::Done)
        );
        service.stop().await.unwrap();
    }
    let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    assert_eq!(get(&c, "seat.control.controller").await["state"], "idle");
    service.stop().await.unwrap();
}

#[tokio::test]
async fn interrupted_repair_is_settled_before_later_events_replace_the_target() {
    use hgl_ai_kit::WayOutcome;
    let (bus, c) = context();
    let p = Projector::default();
    let merge = example("override-record.v1", "merge-done");
    apply(&p, &c, merge.clone(), 1).await;
    let key = "doc.state.unit.lander";
    let original = c.hub.doc_get(key).await.unwrap().unwrap();
    let damage = json!({"damaged":true});
    c.hub
        .doc_update(key, damage.clone(), original.revision)
        .await
        .unwrap();
    let mut v = example("override.state.v1", "rebuild");
    v["body"]["item"]["id"] = json!(key);
    let req = msg(v, 2);
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    let gate = bus.gate(&format!("wrote:{key}"));
    tokio::select! {
        _ = gate.reached()=>{},
        _ = p.way(&c,&req,&ov)=>panic!("repair did not reach target CAS"),
    }
    gate.open();
    let repaired = c.hub.doc_get(key).await.unwrap().unwrap();
    assert_eq!(repaired.value, original.value);
    let next = Projector::default();
    apply(&next, &c, merge, 3).await;
    let latest = c.hub.doc_get(key).await.unwrap().unwrap();
    assert!(latest.revision > repaired.revision);
    let WayOutcome::Done(change) = next.way(&c, &req, &ov).await else {
        panic!("lost repair")
    };
    assert_eq!(change.before, Some(damage));
    assert_eq!(change.after, Some(original.value));
    assert_eq!(change.revision, Some(repaired.revision.0));
    assert_eq!(
        c.hub.doc_get(key).await.unwrap().unwrap().revision,
        latest.revision
    );
}

#[tokio::test]
async fn failure_to_prepare_a_rebuild_leaves_the_target_untouched() {
    let (bus, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 1).await;
    let key = "doc.state.pr.hgl-ai.2410";
    let doc = c.hub.doc_get(key).await.unwrap().unwrap();
    let revision = c
        .hub
        .doc_update(key, json!({"damaged":true}), doc.revision)
        .await
        .unwrap();
    let req = msg(example("override.state.v1", "rebuild"), 2);
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    bus.cut("doc.state.rebuild.event-2", 0);
    let refusal = p.way(&c, &req, &ov).await;
    assert!(matches!(refusal, hgl_ai_kit::WayOutcome::Refused(_)));
    assert_eq!(Projector::default().way(&c, &req, &ov).await, refusal);
    assert_eq!(
        c.hub.doc_get(key).await.unwrap().unwrap().revision,
        revision
    );
}

const LANDER: &str = "doc.state.unit.lander";

async fn damage_lander(bus: &MemoryHub, c: &Ctx, size: usize) -> (Value, Value) {
    let mut merge = example("override-record.v1", "merge-done");
    merge["body"]["reason"] = json!("x".repeat(size));
    let place = bus.inject("evt.lander.override", serde_json::to_vec(&merge).unwrap());
    bus.until(|h| !h.events(&place).is_empty()).await;
    let original = c.hub.doc_get(LANDER).await.unwrap().unwrap();
    c.hub
        .doc_update(LANDER, json!({"damaged":true}), original.revision)
        .await
        .unwrap();
    let mut req = example("override.state.v1", "rebuild");
    req["body"]["item"]["id"] = json!(LANDER);
    (req, original.value)
}

async fn check_repair(bus: &MemoryHub, c: &Ctx, id: &str, original: &Value, revision: u64) {
    let saved = get(c, &format!("override.{id}")).await;
    assert_eq!(saved["outcome"], "done", "{}", saved["refusal"]);
    assert!(saved["before"] == json!({"damaged":true}));
    assert!(saved["after"] == *original);
    assert_eq!(saved["revision"], revision);
    check_override_event(bus, &saved);
}

fn check_override_event(bus: &MemoryHub, saved: &Value) {
    let events: Vec<_> = bus
        .stored()
        .into_iter()
        .filter(|s| s.subject == "evt.state.override")
        .collect();
    assert_eq!(events.len(), 1);
    assert!(events[0].decode().unwrap().body == *saved);
}

#[tokio::test]
async fn racing_rebuild_empty_read_uses_the_winning_journal() {
    for size in [600_000, 100] {
        let (bus, c) = context();
        let a = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        let b = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        let (req, original) = damage_lander(&bus, &c, size).await;
        let id = req["env"]["id"].as_str().unwrap();
        let empty = bus.gate(&format!("get:doc.state.rebuild.{id}"));
        let completed = bus.gate(&format!("wrote:doc.state.rebuild.{id}"));
        let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
        empty.reached().await;
        bus.redeliver(&request);
        completed.reached().await;
        let written = c.hub.doc_get(LANDER).await.unwrap().unwrap();
        assert!(written.value == original);
        empty.open();
        bus.until(|h| !h.events(&request).is_empty()).await;
        completed.open();
        a.stop().await.unwrap();
        b.stop().await.unwrap();
        check_repair(&bus, &c, id, &original, written.revision.0).await;
        assert_eq!(
            c.hub.doc_get(LANDER).await.unwrap().unwrap().revision,
            written.revision
        );
    }
}

#[tokio::test]
async fn racing_rebuild_interrupted_target_write_resumes_through_journal() {
    let (bus, c) = context();
    let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    let (req, original) = damage_lander(&bus, &c, 100).await;
    let id = req["env"]["id"].as_str().unwrap();
    bus.cut(LANDER, 0);
    let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
    service.wait(|s| s.settled.contains(&request)).await;
    service.stop().await.unwrap();
    let written = c.hub.doc_get(LANDER).await.unwrap().unwrap();
    assert!(written.value == original);
    check_repair(&bus, &c, id, &original, written.revision.0).await;
}

#[tokio::test]
async fn racing_rebuild_takeover_preserves_revision_across_later_events() {
    for original_writes_first in [true, false] {
        takeover_during_repair(original_writes_first).await;
    }
}

async fn takeover_during_repair(original_writes_first: bool) {
    let (bus, c) = context();
    let a = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    let (req, original) = damage_lander(&bus, &c, 100).await;
    let id = req["env"]["id"].as_str().unwrap();
    let target = bus.gate(&format!("put:{LANDER}"));
    let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
    target.reached().await;
    let mut b = if original_writes_first {
        let takeover = bus.gate("put:doc.state.event.writer");
        let written = bus.gate(&format!("wrote:{LANDER}"));
        let (started, ()) = tokio::join!(hgl_ai_state::start(c.hub.clone()), async {
            takeover.reached().await;
            target.open();
            written.reached().await;
            takeover.open();
        });
        started.unwrap()
    } else {
        hgl_ai_state::start(c.hub.clone()).await.unwrap()
    };
    let repaired = c.hub.doc_get(LANDER).await.unwrap().unwrap();
    assert!(repaired.value == original);
    let revision = repaired.revision;
    let journal = get(&c, &format!("rebuild.{id}")).await;
    assert_eq!(journal["change"]["revision"], revision.0);
    let mut next = example("override-record.v1", "merge-done");
    next["env"]["id"] = json!("later-merge");
    next["body"]["request"] = json!("later-request");
    let place = bus.inject("evt.lander.override", serde_json::to_vec(&next).unwrap());
    b.wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
        .await;
    let latest = c.hub.doc_get(LANDER).await.unwrap().unwrap();
    assert!(latest.revision > revision && latest.value != original);
    if original_writes_first {
        assert!(a.stop_unless(std::future::ready(())).await.is_none());
        bus.redeliver(&request);
        b.wait(|s| s.settled.contains(&request)).await;
    } else {
        target.open();
        bus.until(|h| !h.events(&request).is_empty()).await;
        a.stop().await.unwrap();
    }
    b.stop().await.unwrap();
    check_repair(&bus, &c, id, &original, revision.0).await;
    assert_eq!(
        c.hub.doc_get(LANDER).await.unwrap().unwrap().revision,
        latest.revision
    );
}

#[tokio::test]
async fn rebuild_decision_fences_an_older_replay_before_refusing() {
    for cut_refusal in [false, true] {
        late_commit_during_rebuild(cut_refusal).await;
    }
}

async fn late_commit_during_rebuild(cut_refusal: bool) {
    let (bus, c) = context();
    let services = [
        hgl_ai_state::start(c.hub.clone()).await.unwrap(),
        hgl_ai_state::start(c.hub.clone()).await.unwrap(),
        hgl_ai_state::start(c.hub.clone()).await.unwrap(),
    ];
    let mut merge = example("override-record.v1", "merge-done");
    let first = bus.inject("evt.lander.override", serde_json::to_vec(&merge).unwrap());
    bus.until(|h| !h.events(&first).is_empty()).await;
    merge["env"]["id"] = json!("next-merge");
    merge["body"]["request"] = json!("next-request");
    let index = format!("doc.state.event.{:020}", first.seq + 1);
    let committing = bus.gate(&format!("put:{index}"));
    let committed = bus.gate(&format!("wrote:{index}"));
    let second = bus.inject("evt.lander.override", serde_json::to_vec(&merge).unwrap());
    committing.reached().await;
    let both = c.hub.doc_get(LANDER).await.unwrap().unwrap();
    let mut req = example("override.state.v1", "rebuild");
    req["body"]["item"]["id"] = json!(LANDER);
    let id = req["env"]["id"].as_str().unwrap();
    let read = bus.gate(&format!("get:{LANDER}"));
    let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
    read.reached().await;
    let install = bus.gate("put:doc.state.event.writer");
    read.open();
    install.reached().await;
    committing.open();
    committed.reached().await;
    // B sees the new fold while A can still install the old one.
    let joined = bus.gate(&format!("get:doc.state.rebuild.{id}"));
    bus.redeliver(&request);
    joined.reached().await;
    if cut_refusal {
        // Recovery must retain the writer's refusal even if it has not
        // reached the journal yet.
        bus.cut(&format!("doc.state.rebuild.{id}"), 0);
    }
    let recording = bus.gate(&format!("get:doc.state.override-claim.{id}"));
    joined.open();
    recording.reached().await;
    install.open();
    bus.until(|h| !h.events(&request).is_empty()).await;
    let after = c.hub.doc_get(LANDER).await.unwrap().unwrap();
    recording.open();
    committed.open();
    bus.until(|h| !h.events(&second).is_empty()).await;
    for service in services {
        service.stop().await.unwrap();
    }
    assert_eq!(after.revision, both.revision);
    let journal = get(&c, &format!("rebuild.{id}")).await;
    let record = get(&c, &format!("override.{id}")).await;
    assert_eq!(record["outcome"], "refused");
    assert_eq!(record["refusal"], "rebuild target moved on");
    assert_eq!(journal["refusal"], record["refusal"]);
    assert!(journal["change"]["revision"].is_null());
    check_override_event(&bus, &record);
}

#[tokio::test]
async fn rebuild_decision_after_failed_create_joins_a_concurrent_repair() {
    for size in [100, 600_000] {
        let (bus, c) = context();
        let a = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        let b = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        let (req, original) = damage_lander(&bus, &c, size).await;
        let id = req["env"]["id"].as_str().unwrap();
        let name = format!("doc.state.rebuild.{id}");
        let target = bus.gate(&format!("get:{LANDER}"));
        bus.cut(&name, 0);
        let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
        target.reached().await;
        let empty = bus.gate(&format!("get:{name}"));
        target.open();
        empty.reached().await;
        let completed = bus.gate(&format!("wrote:{name}"));
        bus.redeliver(&request);
        completed.reached().await;
        let written = c.hub.doc_get(LANDER).await.unwrap().unwrap();
        empty.open();
        bus.until(|h| !h.events(&request).is_empty()).await;
        completed.open();
        a.stop().await.unwrap();
        b.stop().await.unwrap();
        check_repair(&bus, &c, id, &original, written.revision.0).await;
    }
}

#[tokio::test]
async fn rebuild_decision_survives_repeated_target_failures() {
    for (size, cuts) in [(100, 2), (600_000, 2), (100, 5)] {
        let (bus, c) = context();
        let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        let (req, original) = damage_lander(&bus, &c, size).await;
        let id = req["env"]["id"].as_str().unwrap();
        for _ in 0..cuts {
            bus.cut(LANDER, 0);
        }
        if cuts > 2 {
            bus.cut(&format!("doc.state.rebuild.{id}"), 1);
        }
        let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
        service.wait(|s| s.settled.contains(&request)).await;
        service.stop().await.unwrap();
        let next = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        next.stop().await.unwrap();
        let written = c.hub.doc_get(LANDER).await.unwrap().unwrap();
        check_repair(&bus, &c, id, &original, written.revision.0).await;
        let journal = get(&c, &format!("rebuild.{id}")).await;
        assert_eq!(journal["change"]["revision"], written.revision.0);
    }
}

#[path = "support/beside.rs"]
mod beside;
#[path = "support/forward.rs"]
mod forward;
#[path = "support/late.rs"]
mod late;
#[path = "support/past.rs"]
mod past;
#[path = "support/rejection.rs"]
mod rejection;
#[path = "support/saved.rs"]
mod saved;
#[path = "support/whole.rs"]
mod whole;
#[path = "support/wire_cut.rs"]
mod wire_cut;

#[tokio::test]
async fn connected_rejection_cannot_refuse_an_installed_rebuild() {
    for completion in [false, true] {
        let (bus, c) = context();
        let rejecting = rejection::RejectOnce::new(c.hub.clone());
        let mut service = hgl_ai_state::start(rejecting.clone()).await.unwrap();
        let (req, original) = damage_lander(&bus, &c, 100).await;
        let id = req["env"]["id"].as_str().unwrap();
        let journal = format!("doc.state.rebuild.{id}");
        rejecting.arm(if completion { &journal } else { LANDER });
        let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
        service.wait(|s| s.settled.contains(&request)).await;
        service.stop().await.unwrap();
        assert!(rejecting.fired());
        hgl_ai_state::start(c.hub.clone())
            .await
            .unwrap()
            .stop()
            .await
            .unwrap();
        let written = c.hub.doc_get(LANDER).await.unwrap().unwrap();
        check_repair(&bus, &c, id, &original, written.revision.0).await;
        assert_eq!(
            get(&c, &format!("rebuild.{id}")).await["change"]["revision"],
            written.revision.0
        );
    }
}

#[tokio::test]
async fn connected_replay_rejection_must_join_the_competing_prepare() {
    let (bus, c) = context();
    let rejecting = rejection::RejectOnce::new(c.hub.clone());
    let a = hgl_ai_state::start(rejecting.clone()).await.unwrap();
    let b = hgl_ai_state::start(rejecting.clone()).await.unwrap();
    let (req, original) = damage_lander(&bus, &c, 100).await;
    let id = req["env"]["id"].as_str().unwrap();
    let read = bus.gate(&format!("get:{LANDER}"));
    let request = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
    read.reached().await;
    let install = bus.gate("put:doc.state.event.writer");
    read.open();
    install.reached().await;
    let joined = bus.gate(&format!("get:doc.state.rebuild.{id}"));
    rejecting.arm("doc.state.event.");
    bus.redeliver(&request);
    joined.reached().await;
    let recording = bus.gate(&format!("get:doc.state.override-claim.{id}"));
    joined.open();
    recording.reached().await;
    install.open();
    bus.until(|h| !h.events(&request).is_empty()).await;
    recording.open();
    a.stop().await.unwrap();
    b.stop().await.unwrap();
    assert!(rejecting.fired());
    let written = c.hub.doc_get(LANDER).await.unwrap().unwrap();
    check_repair(&bus, &c, id, &original, written.revision.0).await;
}

#[tokio::test]
async fn landing_precedes_observation_of_its_head() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.bridge.turn.v2", "started"), 1).await;
    apply(&p, &c, example("evt.bridge.turn.v2", "ended"), 2).await;
    let mut read = example("evt.forge.pr.v1", "read");
    read["env"]["about"] = json!({"repo":"demo","pr":40,"head":"a".repeat(40)});
    apply(&p, &c, read, 3).await;
    let mut landed = example("evt.lander.landed.v1", "by-rules");
    landed["env"]["about"] = json!({"repo":"demo","issue":12,"pr":40,"head":"b".repeat(40)});
    apply(&p, &c, landed.clone(), 4).await;
    let mut merged = example("evt.forge.pr.v1", "merged");
    merged["env"]["about"] = json!({"repo":"demo","pr":40,"head":"b".repeat(40)});
    for (projector, event, seq) in [
        (&p, None, 4),
        (&p, Some(merged.clone()), 5),
        (&Projector::default(), Some(merged), 5),
    ] {
        if let Some(v) = event {
            apply(projector, &c, v, seq).await;
        }
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["state"]["name"], "DONE");
        assert_eq!(task["landed"]["place"], 4);
        assert!(task.get("slot").is_none() && task.get("pending").is_none());
        let pr = get(&c, "pr.demo.40").await;
        assert_eq!(pr["head"], "b".repeat(40));
        assert_eq!(pr["closed"], true);
        assert_eq!(
            pr["landed"]["merge"],
            landed["body"]["merge"]["merge_commit"]
        );
    }
}

#[tokio::test]
async fn turn_end_cannot_rewrite_an_admitted_note() {
    for cold in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, example("evt.bridge.turn.v2", "started"), 1).await;
        let fresh = Projector::default();
        let handler = if cold { &fresh } else { &p };
        for (field, value) in [
            ("kind", json!("closed")),
            ("seq", json!(115925)),
            ("from", json!("owner")),
            ("id", json!("different")),
        ] {
            for explicit in [false, true] {
                let mut end = example("evt.bridge.turn.v2", "ended");
                let id = end["body"]["notes"][0]["id"].clone();
                end["body"]["notes"] = json!([{"id":id}]);
                if field != "id" {
                    end["body"]["trigger"][0][field] = value.clone();
                }
                if explicit || field == "id" {
                    end["body"]["notes"][0][field] = value.clone();
                }
                assert!(
                    matches!(handler.handle(&c, &msg(end, 2)).await, Handled::Refused(_)),
                    "{field} explicit={explicit} cold={cold}"
                );
            }
        }
        assert!(
            c.hub
                .doc_get("doc.state.event.00000000000000000002")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(get(&c, "task.demo.12").await["slot"]["seq"], 115923);
        assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "busy");
        apply(handler, &c, example("evt.bridge.turn.v2", "ended"), 2).await;
    }
}

#[tokio::test]
async fn partial_findings_keep_the_review_link_and_only_require_text() {
    for missing in ["body", "author"] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, ready(18, &"a".repeat(40)), 1).await;
        apply(
            &p,
            &c,
            example("evt.forge.review.v1", "changes-with-text"),
            2,
        )
        .await;
        let mut finding = example("evt.forge.comment.v1", "finding");
        finding["body"].as_object_mut().unwrap().remove(missing);
        let mut last = finding.clone();
        let mut seq = 3;
        apply(&p, &c, finding, seq).await;
        if missing == "body" {
            assert!(
                get(&c, "thread.demo.17").await["reviews"][0]
                    .get("findings")
                    .is_none()
            );
            last = example("evt.forge.comment.v1", "edited-reply");
            last["body"]["comment"] = json!(502);
            seq += 1;
            apply(&p, &c, last.clone(), seq).await;
        }
        for cold in [false, true] {
            if cold {
                apply(&Projector::default(), &c, last.clone(), seq).await;
            }
            let thread = get(&c, "thread.demo.17").await;
            let f = &thread["reviews"][0]["findings"][0];
            assert_eq!(f["body"], last["body"]["body"]);
            assert_eq!(f["thread"], "502");
            assert_eq!(f["line"], 42);
            if missing == "body" {
                assert_eq!(f["author"], "sam");
            } else {
                assert!(f.get("author").is_none());
            }
        }
    }
}

#[tokio::test]
async fn progress_extensions_cannot_redirect_completion() {
    for key in ["run", "event"] {
        let (_, c) = context();
        let p = Projector::default();
        let done = example("evt.builder.built.v1", "gate-pass-fresh");
        let mut progress = example("evt.builder.progress.v1", "step-starts");
        progress["env"]["about"]["head"] = done["env"]["about"]["head"].clone();
        progress["body"]["work"]["id"] = done["body"]["id"].clone();
        progress["body"][key] = json!("ended");
        apply(&p, &c, progress, 1).await;
        assert_eq!(
            get(&c, "task.hgl-ai.2448").await["state"]["name"],
            "BUILDING"
        );
        for projector in [&p, &Projector::default()] {
            apply(projector, &c, done.clone(), 2).await;
            assert!(
                get(&c, "task.hgl-ai.2448").await.get("progress").is_none(),
                "{key}"
            );
        }
    }
}

#[tokio::test]
async fn earlier_start_disqualifies_a_contradictory_end_on_replay() {
    let (_, c) = context();
    let p = Projector::default();
    let mut end = example("evt.bridge.turn.v2", "ended");
    end["body"]["notes"] = json!([{"id":"note-0007-7c1e"}]);
    end["body"]["trigger"][0]["kind"] = json!("closed");
    apply(&p, &c, end, 2).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "DONE");
    for projector in [&p, &Projector::default()] {
        apply(projector, &c, example("evt.bridge.turn.v2", "started"), 1).await;
        assert_eq!(get(&c, "task.demo.12").await["slot"]["seq"], 115923);
        assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "busy");
    }
}

#[tokio::test]
async fn tester_progress_uses_work_until_the_matching_run_ends() {
    let (_, c) = context();
    let p = Projector::default();
    let mut progress = example("evt.tester.progress.v1", "suite-ends");
    progress["body"]["event"] = json!("ended");
    progress["body"]["run"] = json!("other");
    apply(&p, &c, progress, 1).await;
    let key = "task.hgl-ai.2448";
    assert_eq!(get(&c, key).await["state"]["name"], "TESTING");
    let mut done = example("evt.tester.run.v1", "custom-ended");
    done["env"].as_object_mut().unwrap().remove("about");
    done["body"].as_object_mut().unwrap().remove("task");
    done["body"]["work"] = json!({"id":"other"});
    for projector in [&p, &Projector::default()] {
        apply(projector, &c, done.clone(), 2).await;
        assert!(get(&c, key).await.get("progress").is_none());
    }
}

fn demo_landing() -> Value {
    let mut landed = example("evt.lander.landed.v1", "by-rules");
    landed["env"]["about"] = json!({"repo":"demo","issue":12,"pr":40,"head":"b".repeat(40)});
    landed
}

#[tokio::test]
async fn landing_relinks_the_pr_but_releases_only_the_named_slot() {
    let (bus, c) = context();
    let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    let mut second = decision("assign", 115924);
    second["env"]["about"]["issue"] = json!(17);
    second["body"]["to"] = json!("seat-b");
    let mut landed_place = 0;
    for mut v in [
        decision("assign", 115923),
        second,
        ready(40, &"b".repeat(40)),
        demo_landing(),
    ] {
        v["env"]["id"] = json!(format!("event-{}", landed_place + 1));
        let place = bus.inject(
            v["env"]["kind"].as_str().unwrap(),
            serde_json::to_vec(&v).unwrap(),
        );
        service
            .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
            .await;
        landed_place = place.seq;
    }
    let before = picture(&c).await;
    service.stop().await.unwrap();
    let next = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    next.stop().await.unwrap();
    for snapshot in [&picture(&c).await, &before] {
        let named = &snapshot["doc.state.task.demo.12"];
        assert_eq!(named["state"]["name"], "DONE");
        assert_eq!(named["landed"]["place"], landed_place);
        assert!(named.get("slot").is_none());
        let previous = &snapshot["doc.state.task.demo.17"];
        assert_eq!(previous["slot"]["seq"], 115924);
        assert!(previous.get("landed").is_none() && previous.get("pr").is_none());
        assert_ne!(previous["state"]["name"], "DONE");
        assert_eq!(snapshot["doc.state.pr.demo.40"]["task"]["issue"], 12);
    }
    for key in [
        "task.demo.12",
        "task.demo.17",
        "timeline.demo.12",
        "timeline.demo.17",
        "pr.demo.40",
    ] {
        assert_eq!(
            get(&c, key).await,
            before[&format!("doc.state.{key}")],
            "{key}"
        );
    }
}

#[tokio::test]
async fn conflicting_note_decision_and_turn_are_refused_in_either_order() {
    for cold in [false, true] {
        for decision_first in [false, true] {
            for (action, id, seq) in [
                ("closed", "note-0007-7c1e", 115923),
                ("assign", "other", 115923),
                ("assign", "note-0007-7c1e", 115924),
            ] {
                let (_, c) = context();
                let p = Projector::default();
                let mut d = decision(action, seq);
                d["body"]["note"]["id"] = json!(id);
                let turn = example("evt.bridge.turn.v2", "started");
                let (first, conflict) = if decision_first { (d, turn) } else { (turn, d) };
                apply(&p, &c, first, 1).await;
                let prior = picture(&c).await;
                let fresh = Projector::default();
                let handler = if cold { &fresh } else { &p };
                assert!(
                    matches!(
                        handler.handle(&c, &msg(conflict, 2)).await,
                        Handled::Refused(_)
                    ),
                    "{action} {id} {seq} cold={cold} decision_first={decision_first}"
                );
                assert!(
                    c.hub
                        .doc_get("doc.state.event.00000000000000000002")
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_eq!(picture(&c).await, prior);
                if !decision_first {
                    apply(handler, &c, example("evt.bridge.turn.v2", "ended"), 3).await;
                    assert_eq!(get(&c, "task.demo.12").await["slot"]["seq"], 115923);
                    assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "idle");
                }
            }
        }
    }
}

#[tokio::test]
async fn earlier_admission_supersedes_an_already_indexed_contradiction() {
    let (_, c) = context();
    let p = Projector::default();
    let mut close = decision("closed", 115923);
    close["body"]["note"]["id"] = json!("note-0007-7c1e");
    apply(&p, &c, close, 2).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "DONE");
    apply(&p, &c, example("evt.bridge.turn.v2", "started"), 1).await;
    assert_eq!(get(&c, "task.demo.12").await["slot"]["seq"], 115923);
    apply(
        &Projector::default(),
        &c,
        example("evt.bridge.turn.v2", "ended"),
        3,
    )
    .await;
    assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "idle");
    assert_eq!(get(&c, "task.demo.12").await["slot"]["seq"], 115923);
    assert_eq!(
        get(&c, "timeline.demo.12").await["rows"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn structured_sender_extensions_are_ignored_at_every_match() {
    for cold in [false, true] {
        for extended in ["note", "notes", "trigger", "both"] {
            let (_, c) = context();
            let p = Projector::default();
            let mut start = example("evt.bridge.turn.v2", "started");
            let mut end = example("evt.bridge.turn.v2", "ended-notes-from-a-worker");
            start["body"]["id"] = end["body"]["id"].clone();
            start["body"]["notes"] = end["body"]["notes"].clone();
            start["body"].as_object_mut().unwrap().remove("note");
            if extended == "note" {
                let mut cause = end["body"]["notes"][0].clone();
                cause.as_object_mut().unwrap().remove("id");
                cause["from"]["extra"] = json!(42);
                start["body"]["note"] = cause;
            }
            apply(&p, &c, start, 1).await;
            for source in ["trigger", "notes"] {
                if extended == source || extended == "both" {
                    end["body"][source][0]["from"]["extra"] = json!(42);
                }
            }
            let fresh = Projector::default();
            let handler = if cold { &fresh } else { &p };
            let mut changed = end.clone();
            for source in ["trigger", "notes"] {
                changed["body"][source][0]["from"]["role"] = json!("review");
            }
            assert!(matches!(
                handler.handle(&c, &msg(changed, 2)).await,
                Handled::Refused(_)
            ));
            apply(handler, &c, end.clone(), 2).await;
            assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "idle");
            let before = picture(&c).await;
            apply(&Projector::default(), &c, end, 2).await;
            assert_eq!(picture(&c).await, before);
        }
    }
}

#[tokio::test]
async fn delayed_comparison_cannot_reopen_a_landed_pr() {
    let (_, c) = context();
    let p = Projector::default();
    let landing = demo_landing();
    let pr_event = |name| {
        let mut v = example("evt.forge.pr.v1", name);
        v["env"]["about"] = landing["env"]["about"].clone();
        v
    };
    apply(&p, &c, pr_event("opened"), 1).await;
    apply(&p, &c, landing.clone(), 2).await;
    let landed = get(&c, "pr.demo.40").await["landed"].clone();
    assert!(landed.is_object());
    let mut merged = pr_event("merged");
    merged["body"]["merge"] = landing["body"]["merge"].clone();
    for (seq, v) in [
        (3, pr_event("opened-with-files")),
        (4, merged),
        (5, pr_event("opened-with-files")),
    ] {
        for projector in [&p, &Projector::default()] {
            apply(projector, &c, v.clone(), seq).await;
            let pr = get(&c, "pr.demo.40").await;
            assert_eq!(pr["closed"], true);
            assert_eq!(pr["landed"], landed);
            assert!(get(&c, "task.demo.12").await.get("pr").is_none());
        }
    }
}

#[tokio::test]
async fn pr_decisions_apply_to_the_named_task_only() {
    for action in ["sendback", "closed"] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, decision("assign", 115923), 1).await;
        let mut other = decision("assign", 115924);
        other["env"]["about"]["issue"] = json!(17);
        other["body"]["to"] = json!("seat-b");
        apply(&p, &c, other, 2).await;
        apply(&p, &c, ready(40, &"b".repeat(40)), 3).await;
        apply(&p, &c, demo_landing(), 4).await;
        if action == "closed" {
            apply(&p, &c, decision("sendback", 115925), 5).await;
        }
        let original = get(&c, "task.demo.12").await;
        let mut change = decision(action, 115926);
        change["body"]["to"] = json!("seat-b");
        change["env"]["about"] = json!({"repo":"demo","issue":17,"pr":40,"head":"b".repeat(40)});
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, change.clone(), 6).await;
            let task = get(&c, "task.demo.17").await;
            assert_eq!(task["last"]["seq"], 115926);
            assert_eq!(task.get("slot").is_some(), action == "sendback");
            assert_eq!(get(&c, "task.demo.12").await, original, "{action}");
        }
    }
}

#[tokio::test]
async fn delayed_files_preserve_the_newer_push_and_gate_wait() {
    for (first, files) in [
        ("opened", "opened-with-files"),
        ("synchronized", "synchronized-with-files"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut push = example("evt.forge.pr.v1", "synchronized");
        let mut first = example("evt.forge.pr.v1", first);
        let mut files = example("evt.forge.pr.v1", files);
        first["env"]["about"]["head"] = json!("a".repeat(40));
        files["env"]["about"] = first["env"]["about"].clone();
        push["body"]["push"] = json!(78);
        let mut wait = example("evt.lander.status.v1", "missing-gate");
        wait["env"]["about"] = push["env"]["about"].clone();
        wait["body"]["head"] = push["env"]["about"]["head"].clone();
        apply(&p, &c, first, 1).await;
        apply(&p, &c, push, 2).await;
        apply(&p, &c, wait, 3).await;
        let row = get(&c, "pr.hgl-ai.2410").await;
        assert_eq!(row["waits"]["on"], "gate");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, files.clone(), 4).await;
            assert_eq!(get(&c, "pr.hgl-ai.2410").await, row);
        }
        // A distinct push back to the earlier head is authoritative even
        // when its first delivery already includes the comparison.
        let mut next = example("evt.forge.pr.v1", "synchronized-with-files");
        next["env"]["about"] = files["env"]["about"].clone();
        next["body"]["push"] = json!(79);
        apply(&p, &c, next, 5).await;
        let moved = get(&c, "pr.hgl-ai.2410").await;
        assert_eq!(moved["head"], "a".repeat(40));
        assert!(moved.get("waits").is_none());
    }
}

#[tokio::test]
async fn invalidated_turn_withdraws_its_fleet_and_pr_link_on_replay() {
    for with_pr in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut start = example("evt.bridge.turn.v2", "started");
        if with_pr {
            start["env"]["about"]["pr"] = json!(18);
            start["env"]["about"]["head"] = json!("a".repeat(40));
        }
        apply(&p, &c, start, 2).await;
        assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "busy");
        if with_pr {
            apply(
                &p,
                &c,
                example("evt.forge.review.v1", "changes-with-text"),
                3,
            )
            .await;
            assert_eq!(get(&c, "thread.demo.12").await["reviews"][0]["id"], 45);
        }
        let mut close = decision("closed", 115923);
        close["body"]["note"]["id"] = json!("note-0007-7c1e");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, close.clone(), 1).await;
            let status = command::run(c.hub.as_ref(), &["status".into()])
                .await
                .unwrap()
                .value;
            assert_eq!(status["seats"], json!([]));
            assert_eq!(status["hosts"], json!([]));
            assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "DONE");
            if with_pr {
                assert_eq!(get(&c, "thread.demo.12").await["withdrawn"], true);
                assert!(get(&c, "pr.demo.18").await.get("task").is_none());
            }
        }
    }
}

#[tokio::test]
async fn finding_owner_survives_a_new_task_landing_the_same_head() {
    for late_finding in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let head = "a".repeat(40);
        apply(&p, &c, ready(18, &head), 1).await;
        apply(
            &p,
            &c,
            example("evt.forge.review.v1", "changes-with-text"),
            2,
        )
        .await;
        let finding = example("evt.forge.comment.v1", "finding");
        let mut landing = demo_landing();
        landing["env"]["about"]["head"] = json!(head);
        landing["env"]["about"]["pr"] = json!(18);
        let (third, fourth) = if late_finding {
            (landing, finding)
        } else {
            (finding, landing)
        };
        apply(&p, &c, third, 3).await;
        apply(&p, &c, fourth, 4).await;
        assert_eq!(
            get(&c, "thread.demo.17").await["reviews"][0]["findings"][0]["id"],
            502
        );
        let mut edit = example("evt.forge.comment.v1", "edited-reply");
        edit["body"]["comment"] = json!(502);
        apply(&p, &c, edit.clone(), 5).await;
        assert_eq!(
            get(&c, "thread.demo.17").await["reviews"][0]["findings"][0]["body"],
            edit["body"]["body"]
        );
        let mut deleted = example("evt.forge.comment.v1", "deleted");
        deleted["env"]["about"] = json!({"repo":"demo","pr":18});
        deleted["body"]["number"] = json!(18);
        deleted["body"]["comment"] = json!(502);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, deleted.clone(), 6).await;
            assert!(
                get(&c, "thread.demo.17").await["reviews"][0]
                    .get("findings")
                    .is_none()
            );
            assert!(
                c.hub
                    .doc_get("doc.state.thread.demo.12")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 12);
        }
    }
}

#[tokio::test]
async fn displaced_turn_cannot_supply_evidence_for_the_current_binding() {
    let (_, c) = context();
    let p = Projector::default();
    let bound = example("evt.bridge.seat.v1", "bound");
    let mut start = example("evt.bridge.turn.v2", "started");
    start["body"]["host"] = bound["body"]["host"].clone();
    start["body"]["binding"] = bound["body"]["binding"]["number"].clone();
    apply(&p, &c, bound, 1).await;
    apply(
        &p,
        &c,
        example("evt.bridge.turn.v2", "ended-notes-from-a-worker"),
        2,
    )
    .await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, start.clone(), 3).await;
        assert_eq!(get(&c, "task.demo.12").await["slot"]["seq"], 115923);
        assert_eq!(get(&c, "seat.worker.impl.demo.12").await["state"], "busy");
    }
}

#[tokio::test]
async fn note_ownership_is_unique_across_tasks_in_both_orders() {
    for turn_first in [true, false] {
        for (id, seq) in [
            ("note-0007-7c1e", 115923),
            ("different", 115923),
            ("note-0007-7c1e", 115924),
        ] {
            let start = example("evt.bridge.turn.v2", "started");
            let mut assign = decision("assign", seq);
            assign["env"]["about"]["issue"] = json!(17);
            assign["body"]["note"]["id"] = json!(id);
            let (first, second, winner, loser) = if turn_first {
                (start, assign, 12, 17)
            } else {
                (assign, start, 17, 12)
            };
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, first.clone(), 1).await;
            let before = picture(&c).await;
            for handler in [&p, &Projector::default()] {
                assert!(matches!(
                    handler.handle(&c, &msg(second.clone(), 2)).await,
                    Handled::Refused(_)
                ));
                assert!(
                    c.hub
                        .doc_get("doc.state.event.00000000000000000002")
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_eq!(picture(&c).await, before);
            }

            // The later event can already be indexed when place 1 arrives.
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, second, 2).await;
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, first.clone(), 1).await;
                let winning = get(&c, &format!("task.demo.{winner}")).await;
                assert!(winning["slot"]["seq"].is_u64());
                let losing = get(&c, &format!("task.demo.{loser}")).await;
                assert_eq!(losing["withdrawn"], true);
                assert!(losing.get("slot").is_none());
            }
        }
    }
}

#[tokio::test]
async fn sendback_clears_displaced_open_link_without_assigning_the_old_owner() {
    for assigned in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        if assigned {
            let mut other = decision("assign", 115923);
            other["env"]["about"]["issue"] = json!(17);
            other["body"]["to"] = json!("seat-b");
            apply(&p, &c, other, 1).await;
        }
        apply(&p, &c, ready(40, &"b".repeat(40)), 2).await;
        let old = get(&c, "task.demo.17").await;
        assert_eq!(old["waits"]["on"], "review");
        let mut sendback = decision("sendback", 115924);
        sendback["env"]["about"] = demo_landing()["env"]["about"].clone();
        for (seq, v) in [(3, sendback), (4, demo_landing())] {
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, v.clone(), seq).await;
                let previous = get(&c, "task.demo.17").await;
                assert!(previous.get("pr").is_none());
                if assigned {
                    assert_eq!(previous["waits"]["on"], "turn");
                } else {
                    assert!(previous.get("waits").is_none());
                    assert_eq!(previous["state"]["name"], "QUEUED");
                }
                for field in ["last", "slot", "pending"] {
                    assert_eq!(previous[field], old[field]);
                }
                let owner = get(&c, "task.demo.12").await;
                assert_eq!(get(&c, "pr.demo.40").await["task"]["issue"], 12);
                if seq == 3 {
                    assert_eq!(owner["slot"]["seq"], 115924);
                    assert_eq!(owner["pr"]["number"], 40);
                } else {
                    assert_eq!(owner["state"]["name"], "DONE");
                }
            }
        }
    }
}

#[tokio::test]
async fn future_landing_cannot_claim_a_review_after_a_push_on_restart() {
    let (bus, c) = context();
    let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    let about = json!({"repo":"demo","pr":18,"head":"b".repeat(40)});
    let mut push = example("evt.forge.pr.v1", "synchronized");
    push["env"]["about"] = about.clone();
    let mut review = example("evt.forge.review.v1", "changes-with-text");
    review["env"]["about"] = about.clone();
    let mut landing = demo_landing();
    landing["env"]["about"]["pr"] = json!(18);
    let mut deleted = example("evt.forge.comment.v1", "deleted");
    deleted["env"]["about"] = json!({"repo":"demo","pr":18});
    deleted["body"]["number"] = json!(18);
    deleted["body"]["comment"] = json!(502);
    for (n, mut event) in [
        ready(18, &"a".repeat(40)),
        push,
        review,
        example("evt.forge.comment.v1", "finding"),
        landing,
        deleted,
    ]
    .into_iter()
    .enumerate()
    {
        event["env"]["id"] = json!(format!("event-{n}"));
        let place = bus.inject(
            event["env"]["kind"].as_str().unwrap(),
            serde_json::to_vec(&event).unwrap(),
        );
        service
            .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
            .await;
        if n >= 4 {
            let before = picture(&c).await;
            let findings = &before["doc.state.thread.demo.17"]["reviews"][0]["findings"];
            if n == 4 {
                assert_eq!(findings[0]["id"], 502);
            } else {
                assert!(findings.is_null());
            }
            assert!(!before.contains_key("doc.state.thread.demo.12"));
            service.stop().await.unwrap();
            service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
            let after = picture(&c).await;
            for key in [
                "thread.demo.17",
                "thread.demo.12",
                "timeline.demo.17",
                "timeline.demo.12",
                "task.demo.17",
                "task.demo.12",
                "pr.demo.18",
            ] {
                let full = format!("doc.state.{key}");
                assert_eq!(before.get(&full), after.get(&full), "{key}");
            }
        }
    }
    service.stop().await.unwrap();
}

#[tokio::test]
async fn unseen_reopen_with_files_accepts_a_new_read_after_unmerged_close() {
    let (_, c) = context();
    let p = Projector::default();
    let opened = example("evt.forge.pr.v1", "opened");
    let mut close = opened.clone();
    close["body"] = json!({"kind":"pull-request-closed","closed_at":"2026-12-19T10:00:00Z"});
    let mut reopen = example("evt.forge.pr.v1", "opened-with-files");
    let mut read = example("evt.forge.pr.v1", "read");
    reopen["env"]["about"]["head"] = json!("b".repeat(40));
    read["env"]["about"] = reopen["env"]["about"].clone();
    apply(&p, &c, opened, 1).await;
    apply(&p, &c, close, 2).await;
    apply(&p, &c, reopen, 3).await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, read.clone(), 4).await;
        let row = get(&c, "pr.hgl-ai.2410").await;
        assert!(row.get("closed").is_none());
        assert_eq!(row["head"], "b".repeat(40));
        assert_eq!(row["folded"]["place"], 4);
        assert_eq!(row["checks"], read["body"]["checks"]);
    }
}

fn ready_for(issue: u64, head: &str) -> Value {
    let mut v = ready(18, head);
    v["env"]["about"]["issue"] = json!(issue);
    v["body"]["ready_authors"]["task"]["issue"] = json!(issue);
    v
}

fn forge_pr_at(name: &str, head: &str) -> Value {
    let mut v = example("evt.forge.pr.v1", name);
    v["env"]["about"] = json!({"repo":"demo","pr":18,"head":head});
    v
}

#[tokio::test]
async fn ready_comparison_after_webhook_links_the_pr_and_earlier_review() {
    for (webhook, comparison) in [
        ("opened", "opened-with-files"),
        ("synchronized", "synchronized-with-files"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let a = "a".repeat(40);
        apply(&p, &c, forge_pr_at(webhook, &a), 1).await;
        apply(
            &p,
            &c,
            example("evt.forge.review.v1", "changes-with-text"),
            2,
        )
        .await;
        let mut bound = forge_pr_at(comparison, &a);
        bound["env"]["about"]["issue"] = json!(17);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, bound.clone(), 3).await;
            let pr = get(&c, "pr.demo.18").await;
            assert_eq!(pr["task"]["issue"], 17);
            assert_eq!(pr["files"], bound["body"]["files"]);
            assert_eq!(pr["whole"], bound["body"]["whole"]);
            assert_eq!(get(&c, "task.demo.17").await["pr"]["head"], a);
            assert_eq!(get(&c, "thread.demo.17").await["folded"]["place"], 2);
        }
        let mut replacement = forge_pr_at(comparison, &a);
        replacement["body"]["files"] = json!([]);
        replacement["body"]["whole"] = json!(false);
        apply(&Projector::default(), &c, replacement, 4).await;
        let pr = get(&c, "pr.demo.18").await;
        assert_eq!(pr["task"]["issue"], 17);
        assert_eq!(pr["files"], json!([]));
        assert_eq!(pr["whole"], false);
    }
}

#[tokio::test]
async fn ready_comparison_moves_the_bound_pr_to_a_new_head() {
    for action in ["opened-with-files", "synchronized-with-files"] {
        let (_, c) = context();
        let p = Projector::default();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let mut first = forge_pr_at("opened-with-files", &a);
        first["env"]["about"]["issue"] = json!(17);
        apply(&p, &c, first.clone(), 1).await;
        apply(&p, &c, forge_pr_at("read", &a), 2).await;
        apply(&p, &c, ready_for(17, &b), 3).await;
        assert_eq!(get(&c, "pr.demo.18").await["head"], a);
        let mut next = forge_pr_at(action, &b);
        next["env"]["about"]["issue"] = json!(17);
        next["body"]["files"] = json!(["src/new.rs"]);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, next.clone(), 4).await;
            let pr = get(&c, "pr.demo.18").await;
            assert_eq!(pr["head"], b);
            assert_eq!(pr["task"]["issue"], 17);
            assert_eq!(pr["files"], next["body"]["files"]);
            assert_eq!(pr["whole"], next["body"]["whole"]);
            assert!(pr.get("checks").is_none());
            assert_eq!(get(&c, "task.demo.17").await["pr"]["head"], b);
        }
        let pr = get(&c, "pr.demo.18").await;
        apply(&Projector::default(), &c, first, 5).await;
        assert_eq!(get(&c, "pr.demo.18").await, pr);

        let mut push = forge_pr_at("synchronized", &"c".repeat(40));
        push["body"]["push"] = json!(78);
        apply(&p, &c, push, 6).await;
        let pr = get(&c, "pr.demo.18").await;
        assert_eq!(pr["task"]["issue"], 17);
        assert!(pr.get("files").is_none() && pr.get("whole").is_none());
    }
}

fn close_at(head: &str) -> Value {
    let mut v = forge_pr_at("opened", head);
    v["body"] = json!({"kind":"pull-request-closed","closed_at":"2026-12-19T10:00:00Z"});
    v
}

#[tokio::test]
async fn delayed_bound_opening_cannot_restore_a_displaced_ready_or_closed_head() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for (first, next) in [
        (ready_for(17, &a), forge_pr_at("synchronized", &b)),
        (close_at(&a), forge_pr_at("opened-with-files", &b)),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut wait = example("evt.lander.status.v1", "missing-gate");
        wait["env"]["about"] = next["env"]["about"].clone();
        wait["body"]["repo"] = json!("demo");
        wait["body"]["pr"] = json!(18);
        wait["body"]["head"] = json!(b);
        apply(&p, &c, first, 1).await;
        apply(&p, &c, next, 2).await;
        apply(&p, &c, wait, 3).await;
        let before = get(&c, "pr.demo.18").await;
        assert_eq!(before["head"], b);
        assert_eq!(before["waits"]["on"], "gate");
        let mut late = forge_pr_at("opened-with-files", &a);
        late["env"]["about"]["issue"] = json!(17);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, late.clone(), 4).await;
            assert_eq!(get(&c, "pr.demo.18").await, before);
        }
    }
}

#[tokio::test]
async fn delayed_push_comparison_cannot_rebind_a_return_to_the_same_commit() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let push = |head: &str, id: u64| {
        let mut event = forge_pr_at("synchronized", head);
        event["body"]["push"] = json!(id);
        event
    };
    apply(&p, &c, ready_for(17, &a), 1).await;
    apply(&p, &c, push(&a, 77), 2).await;
    apply(&p, &c, push(&b, 78), 3).await;
    apply(&p, &c, ready_for(12, &b), 4).await;
    apply(&p, &c, push(&a, 79), 5).await;
    apply(&p, &c, forge_pr_at("read", &a), 6).await;
    let before = get(&c, "pr.demo.18").await;
    assert_eq!(before["task"]["issue"], 12);
    let mut late = forge_pr_at("synchronized-with-files", &a);
    late["body"]["push"] = json!(77);
    late["env"]["about"]["issue"] = json!(17);
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, late.clone(), 7).await;
        assert_eq!(get(&c, "pr.demo.18").await, before);
        assert_eq!(get(&c, "task.demo.12").await["pr"]["head"], a);
        assert!(get(&c, "task.demo.17").await.get("pr").is_none());
    }
    let mut current = forge_pr_at("synchronized-with-files", &a);
    current["body"]["push"] = json!(79);
    apply(&Projector::default(), &c, current.clone(), 8).await;
    assert_eq!(
        get(&c, "pr.demo.18").await["files"],
        current["body"]["files"]
    );
}

#[tokio::test]
async fn late_exact_head_link_moves_an_orphan_and_withdraws_the_old_thread() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    apply(
        &p,
        &c,
        example("evt.forge.review.v1", "changes-with-text"),
        1,
    )
    .await;
    apply(&p, &c, example("evt.forge.comment.v1", "finding"), 2).await;
    apply(&p, &c, forge_pr_at("synchronized", &b), 3).await;
    apply(&p, &c, ready_for(17, &b), 4).await;
    assert_eq!(
        get(&c, "thread.demo.17").await["reviews"][0]["findings"][0]["id"],
        502
    );
    let late = ready_for(12, &a);
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, late.clone(), 5).await;
        assert_eq!(get(&c, "thread.demo.17").await["withdrawn"], true);
        assert_eq!(
            get(&c, "thread.demo.12").await["reviews"][0]["findings"][0]["id"],
            502
        );
        assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 17);
        assert!(get(&c, "task.demo.12").await.get("pr").is_none());
        assert!(
            get(&c, "timeline.demo.17").await["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["place"].as_u64().unwrap() > 2)
        );
    }
    let mut deleted = example("evt.forge.comment.v1", "deleted");
    deleted["env"]["about"] = json!({"repo":"demo","pr":18});
    deleted["body"]["number"] = json!(18);
    deleted["body"]["comment"] = json!(502);
    apply(&Projector::default(), &c, deleted, 6).await;
    for issue in [12, 17] {
        assert!(
            !get(&c, &format!("thread.demo.{issue}"))
                .await
                .to_string()
                .contains("502")
        );
    }
}

#[tokio::test]
async fn push_back_to_an_old_head_updates_the_current_owner() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    apply(&p, &c, ready_for(17, &a), 1).await;
    apply(&p, &c, forge_pr_at("synchronized", &b), 2).await;
    let mut sendback = decision("sendback", 115925);
    sendback["env"]["about"] = ready_for(12, &b)["env"]["about"].clone();
    apply(&p, &c, sendback, 3).await;
    apply(&p, &c, ready_for(12, &b), 4).await;
    let mut push = forge_pr_at("synchronized", &a);
    push["body"]["push"] = json!(78);
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, push.clone(), 5).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["pr"]["head"], a);
        assert_ne!(task["waits"]["on"], "review");
        assert!(get(&c, "task.demo.17").await.get("pr").is_none());
    }
}

#[tokio::test]
async fn closing_head_can_arrive_before_its_push() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    apply(&p, &c, forge_pr_at("opened", &a), 1).await;
    apply(&p, &c, ready_for(17, &a), 2).await;
    for (seq, event) in [(3, close_at(&b)), (4, forge_pr_at("synchronized", &b))] {
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, event.clone(), seq).await;
            let pr = get(&c, "pr.demo.18").await;
            assert_eq!(pr["closed"], true);
            assert_eq!(pr["head"], b);
            assert!(get(&c, "task.demo.17").await.get("pr").is_none());
        }
    }
}

#[tokio::test]
async fn confirming_read_reopens_the_same_head_only_after_unmerged_close() {
    for merged in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let a = "a".repeat(40);
        apply(&p, &c, forge_pr_at("opened", &a), 1).await;
        apply(&p, &c, ready_for(17, &a), 2).await;
        let close = if merged {
            forge_pr_at("merged", &a)
        } else {
            close_at(&a)
        };
        apply(&p, &c, close, 3).await;
        apply(&p, &c, forge_pr_at("opened-with-files", &a), 4).await;
        assert_eq!(get(&c, "pr.demo.18").await["closed"], true);
        apply(&p, &c, ready_for(17, &a), 5).await;
        assert!(get(&c, "task.demo.17").await.get("waits").is_none());
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, forge_pr_at("read", &a), 6).await;
            assert_eq!(get(&c, "pr.demo.18").await["closed"] == true, merged);
            assert_eq!(get(&c, "task.demo.17").await.get("pr").is_none(), merged);
            assert_eq!(
                get(&c, "task.demo.17").await["state"]["for"] == "review",
                !merged
            );
        }
    }
}

#[tokio::test]
async fn taskless_reserves_its_note_places_across_restart() {
    for reverse in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let start = inbox_turn("started");
        let assign = decision("assign", 115923);
        let (first, second) = if reverse {
            (assign, start)
        } else {
            (start, assign)
        };
        apply(&p, &c, first, 1).await;
        let before = picture(&c).await;
        for handler in [&p, &Projector::default()] {
            assert!(matches!(
                handler.handle(&c, &msg(second.clone(), 2)).await,
                Handled::Refused(_)
            ));
            assert_eq!(picture(&c).await, before);
            assert!(
                c.hub
                    .doc_get("doc.state.event.00000000000000000002")
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        if !reverse {
            apply(&Projector::default(), &c, inbox_turn("ended"), 3).await;
            assert_eq!(get(&c, "seat.control.controller").await["state"], "idle");
        }
    }
}

#[tokio::test]
async fn recipient_conflict_cannot_admit_another_seats_assignment() {
    for reverse in [false, true] {
        for phase in ["ended", "started"] {
            let (_, c) = context();
            let p = Projector::default();
            let turn = example("evt.bridge.turn.v2", phase);
            let mut assign = decision("assign", 115923);
            assign["body"]["note"]["id"] = json!("note-0007-7c1e");
            assign["body"]["to"] = json!("seat-b");
            let (first, second) = if reverse {
                (turn, assign)
            } else {
                (assign, turn)
            };
            apply(&p, &c, first, 1).await;
            let before = picture(&c).await;
            for handler in [&p, &Projector::default()] {
                assert!(matches!(
                    handler.handle(&c, &msg(second.clone(), 2)).await,
                    Handled::Refused(_)
                ));
                assert_eq!(picture(&c).await, before);
                assert!(
                    c.hub
                        .doc_get("doc.state.event.00000000000000000002")
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            if !reverse {
                let task = get(&c, "task.demo.12").await;
                assert_eq!(task["pending"][0]["in_flight"], true);
                assert_eq!(task["waits"]["on"], "turn");
            }
        }
    }
}

#[tokio::test]
async fn worker_recipient_conflict_compares_declared_parts_in_both_orders() {
    for reverse in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut turn = example("evt.bridge.turn.v2", "ended");
        let mut assign = example(
            "evt.coordinator.decision.v2",
            "v3-sendback-to-a-bound-worker",
        );
        assign["env"]["about"] = turn["env"]["about"].clone();
        assign["body"]["action"] = json!("assign");
        assign["body"]["worker"] = turn["body"]["seat"].clone();
        assign["body"]["note"]["id"] = turn["body"]["notes"][0]["id"].clone();
        assign["body"]["note"]["seq"] = json!(115923);
        turn["body"]["trigger"][0]["to"] = turn["body"]["seat"].clone();
        turn["body"]["trigger"][0]["to"]["extra"] = json!(42);
        let (first, second) = if reverse {
            (turn, assign)
        } else {
            (assign, turn)
        };
        apply(&p, &c, first, 1).await;
        let mut wrong = second.clone();
        if reverse {
            wrong["body"]["worker"]["role"] = json!("review");
        } else {
            wrong["body"]["seat"]["role"] = json!("review");
            wrong["body"]["trigger"][0]["to"]["role"] = json!("review");
        }
        assert!(
            matches!(p.handle(&c, &msg(wrong, 2)).await, Handled::Refused(reason) if reason.contains("NOTE"))
        );
        apply(&Projector::default(), &c, second, 2).await;
        let task = get(&c, "task.demo.12").await;
        assert!(task["pending"][0].get("in_flight").is_none());
        assert!(task.get("waits").is_none());
    }
}

#[tokio::test]
async fn first_opening_with_files_after_close_preserves_intervening_ready() {
    let (_, c) = context();
    let p = Projector::default();
    let a = "a".repeat(40);
    apply(&p, &c, close_at(&a), 1).await;
    apply(&p, &c, forge_pr_at("opened-with-files", &a), 2).await;
    apply(&p, &c, ready_for(17, &a), 3).await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, forge_pr_at("read", &a), 4).await;
        let task = get(&c, "task.demo.17").await;
        assert_eq!(task["pr"]["head"], a);
        assert_eq!(task["state"]["for"], "review");
    }
}

async fn directed_note_conflict(kind: &str, turn: Value, wrong: &str, right: &str) {
    for reverse in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut decision = decision(kind, 115923);
        decision["body"]["note"]["id"] = turn["body"]["notes"][0]["id"].clone();
        decision["body"]["to"] = json!(right);
        let mut conflict = decision.clone();
        conflict["body"]["to"] = json!(wrong);
        let (first, second, valid) = if reverse {
            (turn.clone(), conflict, decision)
        } else {
            let mut valid = turn.clone();
            if kind == "assign" {
                valid["body"]["seat"]["name"] = json!(wrong);
            } else {
                valid["body"]["trigger"][0]["to"] = json!(wrong);
            }
            (conflict, turn.clone(), valid)
        };
        apply(&p, &c, first, 1).await;
        if reverse && kind == "assign" {
            assert_eq!(get(&c, "task.demo.12").await["pending"][0]["seat"], right);
        }
        let before = picture(&c).await;
        for handler in [&p, &Projector::default()] {
            assert!(
                matches!(handler.handle(&c, &msg(second.clone(), 2)).await,
                Handled::Refused(reason) if reason.contains("NOTE")),
                "{kind}, reverse={reverse}"
            );
            assert_eq!(picture(&c).await, before);
        }
        apply(&Projector::default(), &c, valid, 2).await;
        let task = get(&c, "task.demo.12").await;
        assert!(task["pending"][0].get("in_flight").is_none());
        assert!(task.get("waits").is_none());
    }
}

#[tokio::test]
async fn directed_note_checks_control_name_without_legacy_fields() {
    let mut start = example("evt.bridge.turn.v2", "started");
    start["env"].as_object_mut().unwrap().remove("seat");
    start["env"].as_object_mut().unwrap().remove("role");
    let body = &mut start["body"];
    for key in ["binding", "note", "account", "start_head"] {
        body.as_object_mut().unwrap().remove(key);
    }
    body["seat"] = json!({"kind":"control","name":"designer"});
    body["role"] = json!("designer");
    // An assigned control seat works the task itself.
    body["can_write"] = json!(true);
    directed_note_conflict("assign", start, "controller", "designer").await;
}

#[tokio::test]
async fn directed_note_checks_review_and_signoff_recipients() {
    for kind in ["review", "signoff"] {
        let mut turn = example("evt.bridge.turn.v2", "ended");
        turn["body"]["seat"]["role"] = json!("review");
        turn["body"]["role"] = json!("reviewer");
        turn["body"]["notes"][0]["kind"] = json!(kind);
        turn["body"]["trigger"][0]["kind"] = json!(kind);
        directed_note_conflict(kind, turn, "seat-b", "seat-a").await;
    }
}

#[tokio::test]
async fn moved_note_can_wait_for_its_destination() {
    let (_, c) = context();
    let p = Projector::default();
    let moved = example("evt.bridge.note.v1", "ended-move");
    let mut taken = moved.clone();
    taken["body"]["state"] = json!("taken");
    taken["body"].as_object_mut().unwrap().remove("end");
    let mut source = taken.clone();
    source["body"].as_object_mut().unwrap().remove("moved_to");
    apply(&p, &c, source, 1).await;
    taken["body"]["seat"] = taken["body"]
        .as_object_mut()
        .unwrap()
        .remove("moved_to")
        .unwrap();
    apply(&p, &c, moved, 2).await;
    assert_eq!(get(&c, "task.demo.16").await["state"]["for"], "turn");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, taken.clone(), 3).await;
        let task = get(&c, "task.demo.16").await;
        assert_eq!(task["state"]["for"], "turn");
        assert_eq!(task["state"]["detail"], "build");
        assert_eq!(task["state"]["place"], 1);
        let history = get(&c, "timeline.demo.16").await;
        for i in [1, 2] {
            assert!(history["rows"][i].get("change").is_none());
        }
    }
    taken["body"]["state"] = json!("ended");
    taken["body"]["end"] = json!("drop");
    taken["body"]["reason"] = json!("cleared");
    apply(&Projector::default(), &c, taken, 4).await;
    assert_eq!(get(&c, "task.demo.16").await["state"]["name"], "QUEUED");
}

#[tokio::test]
async fn turn_notice_keeps_wait_until_admission() {
    let (_, c) = context();
    let p = Projector::default();
    let start = example("evt.bridge.turn.v2", "started");
    let mut notice = example("evt.bridge.note.v1", "taken");
    notice["body"]["kind"] = json!("note.assign");
    notice["body"]["seat"] = start["body"]["seat"].clone();
    notice["body"]["note"] = start["body"]["notes"][0]["id"].clone();
    apply(&p, &c, notice.clone(), 1).await;
    notice["body"]["state"] = json!("ended");
    notice["body"]["end"] = json!("turn");
    notice["body"]["turn"] = start["body"]["id"].clone();
    apply(&p, &c, notice, 2).await;
    let task = get(&c, "task.demo.12").await;
    assert_eq!(task["state"]["for"], "turn");
    assert_eq!(task["state"]["place"], 1);
    apply(&Projector::default(), &c, start, 3).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
    assert!(
        get(&c, "timeline.demo.12").await["rows"][1]
            .get("change")
            .is_none()
    );
}

#[tokio::test]
async fn matching_gate_result_settles_wait_with_distinct_work_id() {
    let (_, c) = context();
    let p = Projector::default();
    let b = "b".repeat(40);
    apply(&p, &c, ready_for(17, &"a".repeat(40)), 1).await;
    let push = forge_pr_at("synchronized", &b);
    let mut blocked = example("evt.builder.not_run.v1", "no-builder");
    let mut pass = example("evt.builder.built.v1", "gate-pass-fresh");
    pass["body"].as_object_mut().unwrap().remove("replaces");
    blocked["body"]["base_sha"] = pass["body"]["base_sha"].clone();
    for item in [&mut blocked, &mut pass] {
        item["env"]["about"] = push["env"]["about"].clone();
        item["body"]["repo"] = json!("demo");
        item["body"]["head"] = json!(b);
    }
    apply(&p, &c, push, 2).await;
    apply(&p, &c, blocked, 3).await;
    apply(&p, &c, pass.clone(), 4).await;
    assert_eq!(get(&c, "task.demo.17").await["state"]["for"], "build");
    pass["body"]["arch"] = json!("aarch64");
    pass["body"]["id"] = json!("20261218-172959-aaaaaa");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, pass.clone(), 5).await;
        assert!(get(&c, "pr.demo.18").await.get("waits").is_none());
        assert_eq!(get(&c, "task.demo.17").await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn matching_gate_replacement_without_a_pr_refreshes_the_task() {
    for with_base in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut blocked = example("evt.builder.not_run.v1", "no-builder");
        let mut replacement = example("evt.builder.built.v1", "gate-pass-fresh");
        if with_base {
            blocked["body"]["base_sha"] = replacement["body"]["base_sha"].clone();
        }
        blocked["env"]["about"]["issue"] = json!(17);
        replacement["body"]["replaces"] = blocked["body"]["id"].clone();
        replacement["env"]["about"]
            .as_object_mut()
            .unwrap()
            .remove("pr");
        apply(&p, &c, blocked, 1).await;
        assert_eq!(get(&c, "task.hgl-ai.17").await["state"]["for"], "build");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, replacement.clone(), 2).await;
            assert!(get(&c, "pr.hgl-ai.2420").await.get("waits").is_none());
            assert_eq!(get(&c, "task.hgl-ai.17").await["state"]["name"], "QUEUED");
        }
    }
}

#[tokio::test]
async fn pending_ready_waits_for_its_exact_forge_head() {
    for previous in [12, 17] {
        let (_, c) = context();
        let p = Projector::default();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        apply(&p, &c, forge_pr_at("opened", &a), 1).await;
        apply(&p, &c, ready_for(previous, &a), 2).await;
        apply(&p, &c, ready_for(17, &b), 3).await;
        apply(&p, &c, forge_pr_at("read", &a), 4).await;
        assert_eq!(get(&c, "pr.demo.18").await["head"], a);
        assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], previous);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, forge_pr_at("synchronized", &b), 5).await;
            let task = get(&c, "task.demo.17").await;
            assert_eq!(task["pr"]["head"], b);
            assert_eq!(task["state"]["for"], "review");
            if previous != 17 {
                assert!(get(&c, "task.demo.12").await.get("pr").is_none());
            }
        }
    }
}

#[tokio::test]
async fn bridge_notices_bind_review_to_the_recorded_seat_and_turn() {
    let (_, c) = context();
    let p = Projector::default();
    let taken = example("evt.bridge.note.v1", "taken");
    let notice = example("evt.bridge.note.v1", "ended-turn");
    let mut end = example("evt.bridge.turn.v2", "ended");
    end["body"]["notes"][0]["id"] = taken["body"]["note"].clone();
    end["body"]["notes"][0]["kind"] = json!("review");
    end["body"]["trigger"][0]["kind"] = json!("review");
    end["body"]["role"] = json!("reviewer");
    end["body"]["seat"] = taken["body"]["seat"].clone();
    end["body"]["id"] = notice["body"]["turn"].clone();
    apply(&p, &c, readied("demo", 12), 1).await;
    apply(&p, &c, taken, 2).await;
    for seq in [3, 4] {
        if seq == 4 {
            apply(&p, &c, notice.clone(), 3).await;
        }
        let before = picture(&c).await;
        for (wrong_seat, wrong_turn) in [(true, false), (true, true), (false, true)] {
            if seq == 3 && !wrong_seat {
                continue;
            }
            let mut wrong = end.clone();
            if wrong_seat {
                wrong["body"]["seat"]["role"] = json!("review-final");
            }
            if wrong_turn {
                wrong["body"]["id"] = json!("20261219T100000Z-another");
            }
            for handler in [&p, &Projector::default()] {
                assert!(matches!(
                    handler.handle(&c, &msg(wrong.clone(), seq)).await,
                    Handled::Refused(_)
                ));
                assert_eq!(picture(&c).await, before);
            }
        }
    }
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "review");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, end.clone(), 4).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn bridge_notices_prevent_conflicting_decisions_in_both_orders() {
    let notice = example("evt.bridge.note.v1", "taken");
    for (kind, issue) in [("closed", 12), ("review", 17)] {
        let mut decision = decision(kind, 115923);
        decision["body"]["note"]["id"] = notice["body"]["note"].clone();
        decision["env"]["about"]["issue"] = json!(issue);
        for (first, second) in [
            (notice.clone(), decision.clone()),
            (decision.clone(), notice.clone()),
        ] {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, first, 1).await;
            let before = picture(&c).await;
            for handler in [&p, &Projector::default()] {
                assert!(matches!(
                    handler.handle(&c, &msg(second.clone(), 2)).await,
                    Handled::Refused(_)
                ));
                assert_eq!(picture(&c).await, before);
            }
        }
    }
}

#[tokio::test]
async fn bridge_notices_invalidate_a_later_admission_on_ordered_replay() {
    let (_, c) = context();
    let p = Projector::default();
    let notice = example("evt.bridge.note.v1", "ended-turn");
    let mut turn = example("evt.bridge.turn.v2", "ended");
    turn["body"]["notes"][0]["id"] = notice["body"]["note"].clone();
    turn["body"]["notes"][0]["kind"] = json!("review");
    turn["body"]["trigger"][0]["kind"] = json!("review");
    turn["body"]["role"] = json!("reviewer");
    turn["body"]["seat"] = notice["body"]["seat"].clone();
    apply(&p, &c, readied("demo", 12), 1).await;
    apply(&p, &c, example("evt.bridge.note.v1", "taken"), 2).await;
    apply(&p, &c, turn, 4).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "QUEUED");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, notice.clone(), 3).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "review");
        assert_eq!(
            get(&c, "timeline.demo.12").await["rows"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }
}

#[tokio::test]
async fn pending_ready_does_not_revive_a_stale_wait_on_a_return_push() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    apply(&p, &c, forge_pr_at("opened", &a), 1).await;
    apply(&p, &c, ready_for(17, &a), 2).await;
    apply(&p, &c, forge_pr_at("synchronized", &b), 3).await;
    apply(&p, &c, ready_for(12, &a), 4).await;
    let mut push = forge_pr_at("synchronized", &a);
    push["body"]["push"] = json!(78);
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, push.clone(), 5).await;
        assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 17);
        assert_eq!(get(&c, "task.demo.17").await["state"]["name"], "QUEUED");
        assert!(get(&c, "task.demo.12").await.get("pr").is_none());
    }
}

#[tokio::test]
async fn pending_ready_for_a_reopen_expires_when_another_head_reopens() {
    for reopen in ["read", "opened-with-files"] {
        let (_, c) = context();
        let p = Projector::default();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        for (i, event) in [
            forge_pr_at("opened", &a),
            ready_for(17, &a),
            close_at(&a),
            ready_for(12, &a),
            forge_pr_at(reopen, &b),
            ready_for(17, &b),
        ]
        .into_iter()
        .enumerate()
        {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, forge_pr_at("synchronized", &a), 7).await;
            assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 17);
            let task = get(&c, "task.demo.17").await;
            assert_eq!(task["pr"]["head"], a);
            assert_eq!(task["state"]["name"], "QUEUED");
            assert!(get(&c, "task.demo.12").await.get("pr").is_none());
        }
    }
}

#[tokio::test]
async fn pending_ready_for_an_unseen_push_survives_a_same_head_reopen() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    apply(&p, &c, forge_pr_at("opened", &a), 1).await;
    apply(&p, &c, ready_for(17, &a), 2).await;
    apply(&p, &c, close_at(&a), 3).await;
    apply(&p, &c, ready_for(12, &b), 4).await;
    apply(&p, &c, forge_pr_at("read", &a), 5).await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, forge_pr_at("synchronized", &b), 6).await;
        assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 12);
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "review");
    }
}

#[tokio::test]
async fn moved_note_can_run_on_the_destination_topic_only_for_its_task() {
    let (_, c) = context();
    let p = Projector::default();
    let moved = example("evt.bridge.note.v1", "ended-move");
    let mut taken = moved.clone();
    let b = taken["body"].as_object_mut().unwrap();
    b.remove("end");
    let to = b.remove("moved_to").unwrap();
    b.insert("seat".into(), to);
    b.insert("state".into(), json!("taken"));
    let mut turn = example("evt.bridge.turn.v2", "ended");
    turn["env"]["about"] = moved["env"]["about"].clone();
    let body = &mut turn["body"];
    for k in ["target", "start_head", "end_head", "forge_has", "trigger"] {
        body.as_object_mut().unwrap().remove(k);
    }
    body["role"] = json!("controller");
    body["can_write"] = json!(false);
    body["seat"] = json!({"kind":"topic","name":"controller","repo":"demo","issue":16});
    body["task"] = moved["env"]["about"].clone();
    body["notes"] =
        json!([{"id":moved["body"]["note"],"seq":115923,"kind":"build","from":"builder"}]);
    apply(&p, &c, moved, 1).await;
    apply(&p, &c, taken, 2).await;
    let before = picture(&c).await;
    let mut wrong_name = turn.clone();
    wrong_name["body"]["seat"]["name"] = json!("designer");
    let mut wrong_task = turn.clone();
    wrong_task["env"]["about"]["issue"] = json!(17);
    wrong_task["body"]["seat"]["issue"] = json!(17);
    wrong_task["body"]["task"]["issue"] = json!(17);
    for handler in [&p, &Projector::default()] {
        for wrong in [&wrong_name, &wrong_task] {
            assert!(matches!(
                handler.handle(&c, &msg(wrong.clone(), 3)).await,
                Handled::Refused(_)
            ));
            assert_eq!(picture(&c).await, before);
        }
    }
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, turn.clone(), 3).await;
        assert_eq!(get(&c, "task.demo.16").await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn coordinator_move_is_refused_from_sender_or_decision_evidence() {
    let mut moved = example("evt.bridge.note.v1", "ended-move");
    let mut assign = example(
        "evt.coordinator.decision.v2",
        "v3-sendback-to-a-bound-worker",
    );
    assign["env"]["about"] = moved["env"]["about"].clone();
    assign["body"]["action"] = json!("assign");
    assign["body"]["worker"] = moved["body"]["seat"].clone();
    assign["body"]["note"]["id"] = moved["body"]["note"].clone();
    moved["body"]["kind"] = json!("note.assign");
    moved["body"]["sender"] = json!("coordinator");
    moved["body"]["moved_to"] = json!({"kind":"worker","role":"review","repo":"demo","issue":16});
    let mut anonymous = moved.clone();
    anonymous["body"].as_object_mut().unwrap().remove("sender");
    anonymous["body"].as_object_mut().unwrap().remove("kind");
    let mut taken = moved.clone();
    taken["body"]["state"] = json!("taken");
    for k in ["end", "moved_to"] {
        taken["body"].as_object_mut().unwrap().remove(k);
    }
    for (first, invalid) in [
        (None, moved.clone()),
        (Some(assign.clone()), moved),
        (Some(taken), anonymous.clone()),
        (Some(assign.clone()), anonymous.clone()),
        (Some(anonymous), assign),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        if let Some(event) = first {
            apply(&p, &c, event, 1).await;
        }
        let before = picture(&c).await;
        for handler in [&p, &Projector::default()] {
            assert!(matches!(
                handler.handle(&c, &msg(invalid.clone(), 2)).await,
                Handled::Refused(_)
            ));
            assert_eq!(picture(&c).await, before);
        }
    }
}

#[tokio::test]
async fn replaced_work_and_tests_of_its_build_are_inert_in_both_orders() {
    for (test, restated) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut blocked = if test {
            example("evt.tester.not_run.v1", "no-tester")
        } else {
            example("evt.builder.not_run.v1", "no-builder")
        };
        blocked["env"]["about"]["issue"] = json!(17);
        let mut replacement = example("evt.builder.built.v1", "gate-pass-fresh");
        replacement["env"]["about"]
            .as_object_mut()
            .unwrap()
            .remove("pr");
        if restated {
            blocked["body"]["reused"] =
                json!({"from":"20261127-083000-aaaabc","host":"lab1","how":"attached"});
        }
        let replaced = if restated {
            &blocked["body"]["reused"]["from"]
        } else {
            &blocked["body"][if test { "build" } else { "id" }]
        };
        replacement["body"]["replaces"] = replaced.clone();
        for (first, second) in [
            (blocked.clone(), replacement.clone()),
            (replacement.clone(), blocked.clone()),
        ] {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, first, 1).await;
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, second.clone(), 2).await;
                assert_eq!(
                    get(&c, "pr.hgl-ai.2420").await["gate_replaced"][0],
                    *replaced
                );
                assert_eq!(get(&c, "task.hgl-ai.17").await["state"]["name"], "QUEUED");
            }
        }
    }
}

#[tokio::test]
async fn coordinator_move_cannot_authorize_a_different_worker() {
    let (_, c) = context();
    let p = Projector::default();
    let mut assign = decision("assign", 115923);
    let mut turn = example("evt.bridge.turn.v2", "ended");
    let mut moved = example("evt.bridge.note.v1", "ended-move");
    assign["body"]["note"]["id"] = turn["body"]["notes"][0]["id"].clone();
    moved["env"]["about"] = turn["env"]["about"].clone();
    moved["body"]["task"] = turn["body"]["task"].clone();
    moved["body"]["seat"] = turn["body"]["seat"].clone();
    moved["body"]["note"] = assign["body"]["note"]["id"].clone();
    moved["body"]["kind"] = json!("note.assign");
    moved["body"]["sender"] = json!("coordinator");
    turn["body"]["seat"]["role"] = json!("review");
    turn["body"]["trigger"][0]["to"] = json!("seat-b");
    moved["body"]["moved_to"] = turn["body"]["seat"].clone();
    apply(&p, &c, assign, 1).await;
    for handler in [&p, &Projector::default()] {
        for (seq, event) in [(2, &moved), (3, &turn)] {
            assert!(matches!(
                handler.handle(&c, &msg(event.clone(), seq)).await,
                Handled::Refused(_)
            ));
        }
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["pending"][0]["in_flight"], true);
        assert_eq!(task["state"]["for"], "turn");
    }
}

#[tokio::test]
async fn headless_reopen_defers_the_ready_choice_until_a_head_is_confirmed() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for head in [&a, &b] {
        let (_, c) = context();
        let p = Projector::default();
        let mut reopen = forge_pr_at("opened", &a);
        reopen["env"]["about"]
            .as_object_mut()
            .unwrap()
            .remove("head");
        for (i, event) in [
            forge_pr_at("opened", &a),
            ready_for(17, &a),
            close_at(&a),
            ready_for(17, &a),
            reopen,
        ]
        .into_iter()
        .enumerate()
        {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        assert!(get(&c, "task.demo.17").await.get("waits").is_none());
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, forge_pr_at("read", head), 6).await;
            let task = get(&c, "task.demo.17").await;
            assert_eq!(task["pr"]["head"], *head);
            assert_eq!(task["state"]["for"] == "review", head == &a);
        }
        if head == &b {
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, forge_pr_at("synchronized", &a), 7).await;
                assert!(get(&c, "task.demo.17").await.get("waits").is_none());
            }
        }
    }
}

#[tokio::test]
async fn anonymous_move_cannot_admit_coordinator_only_kinds() {
    let mut moved = example("evt.bridge.note.v1", "ended-move");
    let mut start = example("evt.bridge.turn.v2", "started");
    start["env"].as_object_mut().unwrap().remove("seat");
    start["body"].as_object_mut().unwrap().remove("note");
    moved["env"]["about"] = start["env"]["about"].clone();
    moved["body"]["task"] = start["body"]["task"].clone();
    moved["body"]["seat"] = start["body"]["seat"].clone();
    moved["body"]["note"] = start["body"]["notes"][0]["id"].clone();
    moved["body"].as_object_mut().unwrap().remove("sender");
    moved["body"].as_object_mut().unwrap().remove("kind");
    start["body"]["notes"][0]
        .as_object_mut()
        .unwrap()
        .remove("from");
    start["body"]["seat"]["role"] = json!("review");
    start["body"]["role"] = json!("reviewer");
    moved["body"]["moved_to"] = start["body"]["seat"].clone();
    for kind in [
        "assign",
        "review",
        "signoff",
        "sendback",
        "landed",
        "closed",
        "pin",
        "debug",
        "write-tests",
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut named = moved.clone();
        named["body"]["kind"] = json!(format!("note.{kind}"));
        start["body"]["notes"][0]["kind"] = json!(kind);
        assert!(
            matches!(p.handle(&c, &msg(named, 1)).await, Handled::Refused(_)),
            "{kind} move"
        );
        apply(&p, &c, moved.clone(), 1).await;
        let before = picture(&c).await;
        for handler in [&p, &Projector::default()] {
            assert!(
                matches!(
                    handler.handle(&c, &msg(start.clone(), 2)).await,
                    Handled::Refused(_)
                ),
                "{kind} admission"
            );
            assert_eq!(picture(&c).await, before);
        }
    }
}

#[tokio::test]
async fn replaced_result_cannot_take_a_pr_or_settle_an_unrelated_test() {
    let mut test = example("evt.tester.not_run.v1", "no-tester");
    test["env"]["about"]["issue"] = json!(12);
    let mut late = example("evt.builder.not_run.v1", "no-builder");
    late["env"]["about"]["issue"] = json!(17);
    let mut replacement = example("evt.builder.built.v1", "gate-pass-fresh");
    replacement["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("pr");
    replacement["body"]["replaces"] = late["body"]["id"].clone();
    for reverse in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, test.clone(), 1).await;
        let (first, second) = if reverse {
            ((3, &late), (2, &replacement))
        } else {
            ((2, &replacement), (3, &late))
        };
        apply(&p, &c, first.1.clone(), first.0).await;
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, second.1.clone(), second.0).await;
            assert_eq!(get(&c, "pr.hgl-ai.2420").await["task"]["issue"], 12);
            let task = get(&c, "task.hgl-ai.12").await;
            assert_eq!(task["pr"]["number"], 2420);
            assert_eq!(task["state"]["for"], "test");
            assert_eq!(task["state"]["place"], 1);
            assert!(get(&c, "task.hgl-ai.17").await.get("pr").is_none());
        }
    }
}

#[tokio::test]
async fn replaced_result_cannot_supply_an_orphan_review_link_in_discovery() {
    let (_, c) = context();
    let p = Projector::default();
    let review = example("evt.forge.review.v1", "changes-with-text");
    let mut late = example("evt.builder.not_run.v1", "no-builder");
    let mut replacement = example("evt.builder.built.v1", "gate-pass-fresh");
    for event in [&mut late, &mut replacement] {
        event["env"]["about"] = review["env"]["about"].clone();
        event["body"]["repo"] = json!("demo");
        event["body"]["head"] = review["env"]["about"]["head"].clone();
    }
    late["env"]["about"]["issue"] = json!(17);
    replacement["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("pr");
    replacement["body"]["replaces"] = late["body"]["id"].clone();
    apply(&p, &c, review, 1).await;
    apply(&p, &c, replacement, 2).await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, late.clone(), 3).await;
        assert!(get(&c, "pr.demo.18").await.get("task").is_none());
        assert!(
            c.hub
                .doc_get("doc.state.thread.demo.17")
                .await
                .unwrap()
                .is_none()
        );
    }
    let ready = ready_for(12, &"a".repeat(40));
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, ready.clone(), 4).await;
        assert_eq!(get(&c, "thread.demo.12").await["reviews"][0]["id"], 45);
        assert!(
            c.hub
                .doc_get("doc.state.thread.demo.17")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn headless_reopen_prefers_a_newer_ready_before_confirmation() {
    let (_, c) = context();
    let p = Projector::default();
    let a = "a".repeat(40);
    let mut reopen = forge_pr_at("opened", &a);
    reopen["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("head");
    for (i, event) in [
        forge_pr_at("opened", &a),
        ready_for(17, &a),
        close_at(&a),
        ready_for(12, &a),
        reopen,
        ready_for(17, &a),
    ]
    .into_iter()
    .enumerate()
    {
        apply(&p, &c, event, i as u64 + 1).await;
    }
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, forge_pr_at("read", &a), 7).await;
        assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 17);
        assert_eq!(get(&c, "task.demo.17").await["state"]["for"], "review");
        assert!(get(&c, "task.demo.12").await.get("pr").is_none());
    }
}

#[tokio::test]
async fn reopening_order_does_not_depend_on_a_head_in_the_opening() {
    for headless in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        for (i, event) in [
            forge_pr_at("opened", &a),
            ready(18, &a),
            close_at(&a),
            ready(19, &b),
            ready(18, &a),
        ]
        .into_iter()
        .enumerate()
        {
            apply(&p, &c, event, i as u64 + 1).await;
        }
        let task = "task.demo.17";
        assert_eq!(get(&c, task).await["pr"]["number"], 19);
        if headless {
            let mut reopen = forge_pr_at("opened", &a);
            reopen["env"]["about"]
                .as_object_mut()
                .unwrap()
                .remove("head");
            apply(&p, &c, reopen, 6).await;
            assert_eq!(get(&c, task).await["pr"]["number"], 18);
            assert!(get(&c, task).await.get("waits").is_none());
        }
        let mut close = close_at(&b);
        close["env"]["about"]["pr"] = json!(19);
        for (i, event) in [forge_pr_at("read", &a), close].into_iter().enumerate() {
            for handler in [&p, &Projector::default()] {
                apply(
                    handler,
                    &c,
                    event.clone(),
                    6 + u64::from(headless) + i as u64,
                )
                .await;
                let row = get(&c, task).await;
                assert_eq!(row["pr"], json!({"number":18,"head":a}));
                assert_eq!(row["state"]["name"], "WAITING");
                assert_eq!(row["state"]["for"], "review");
            }
        }
    }
}

async fn replace_builder(p: &Projector, c: &Ctx, obsolete: bool) {
    let mut late = example("evt.builder.not_run.v1", "no-builder");
    late["env"]["about"]["issue"] = json!(17);
    let mut replacement = example("evt.builder.built.v1", "gate-pass-fresh");
    replacement["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("pr");
    replacement["body"]["replaces"] = late["body"]["id"].clone();
    apply(p, c, replacement, 1).await;
    if obsolete {
        apply(p, c, late, 2).await;
    }
}

fn headless_test() -> Value {
    let mut test = example("evt.tester.not_run.v1", "no-tester");
    test["env"]["about"].as_object_mut().unwrap().remove("head");
    test["body"].as_object_mut().unwrap().remove("head");
    test
}

#[tokio::test]
async fn replacement_only_head_cannot_bind_a_headless_test_wait() {
    for obsolete in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        replace_builder(&p, &c, obsolete).await;
        let mut test = headless_test();
        test["env"]["about"]["issue"] = json!(12);
        let seq = 2 + u64::from(obsolete);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, test.clone(), seq).await;
            let task = get(&c, "task.hgl-ai.12").await;
            assert_eq!(task["state"]["for"], "test");
            assert!(task.get("pr").is_none());
            if obsolete {
                assert!(get(&c, "pr.hgl-ai.2420").await.get("task").is_none());
            }
        }
        let b = "b".repeat(40);
        let mut read = example("evt.forge.pr.v1", "read");
        read["env"]["about"] = json!({"repo":"hgl-ai","pr":2420,"head":b});
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, read.clone(), seq + 1).await;
            let task = get(&c, "task.hgl-ai.12").await;
            assert_eq!(task["pr"], json!({"number":2420,"head":b}));
            assert_eq!(task["state"]["for"], "test");
            assert_eq!(task["state"]["place"], seq);
            let pr = get(&c, "pr.hgl-ai.2420").await;
            assert_eq!(pr["task"]["issue"], 12);
            assert_eq!(pr["gate_replaced"][0], "20261218-172959-0c1d2e");
        }
    }
}

async fn apply_obsolete_builder(p: &Projector, c: &Ctx, a: &str) {
    let mut late = example("evt.builder.not_run.v1", "no-builder");
    late["env"]["about"] = ready(18, a)["env"]["about"].clone();
    late["body"]["repo"] = json!("demo");
    late["body"]["head"] = json!(a);
    let mut replacement = example("evt.builder.built.v1", "gate-pass-fresh");
    replacement["env"]["about"] = json!({"repo":"demo","head":replacement["body"]["head"]});
    replacement["body"]["repo"] = json!("demo");
    replacement["body"]["replaces"] = late["body"]["id"].clone();
    apply(p, c, replacement, 1).await;
    apply(p, c, late, 2).await;
}

#[tokio::test]
async fn replacement_only_document_tracks_headless_closure_without_an_owner() {
    let (_, c) = context();
    let p = Projector::default();
    let a = "a".repeat(40);
    apply_obsolete_builder(&p, &c, &a).await;
    for (i, mut event) in [close_at(&a), forge_pr_at("opened", &a)]
        .into_iter()
        .enumerate()
    {
        event["env"]["about"]
            .as_object_mut()
            .unwrap()
            .remove("head");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, event.clone(), 3 + i as u64).await;
            let pr = get(&c, "pr.demo.18").await;
            assert_eq!(pr["closed"] == true, i == 0);
            assert!(pr.get("task").is_none());
            assert!(get(&c, "task.demo.17").await.get("pr").is_none());
        }
    }
}

#[tokio::test]
async fn headless_opening_order_precedes_the_first_live_read() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for placeholder in [false, true] {
        for headless in [false, true] {
            let (_, c) = context();
            let p = Projector::default();
            if placeholder {
                apply_obsolete_builder(&p, &c, &a).await;
            }
            let mut close = close_at(&a);
            close["env"]["about"]
                .as_object_mut()
                .unwrap()
                .remove("head");
            let mut reopen = forge_pr_at("opened", &a);
            if headless {
                reopen["env"]["about"]
                    .as_object_mut()
                    .unwrap()
                    .remove("head");
            }
            let mut other = forge_pr_at("opened", &b);
            other["env"]["about"]["pr"] = json!(19);
            let first = if placeholder { 3 } else { 1 };
            for (i, event) in [close, ready(18, &a), reopen, other, ready(19, &b)]
                .into_iter()
                .enumerate()
            {
                apply(&p, &c, event, first + i as u64).await;
            }
            let task = "task.demo.17";
            assert_eq!(get(&c, task).await["pr"]["number"], 19);
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, forge_pr_at("read", &a), first + 5).await;
                let row = get(&c, task).await;
                assert_eq!(row["pr"], json!({"number":19, "head":b}));
                assert_eq!(row["state"]["for"], "review");
                assert_eq!(row["state"]["place"], first + 4);
                assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 17);
            }
        }
    }
}

#[tokio::test]
async fn headless_work_wait_stays_with_its_pr() {
    let mut read = example("evt.forge.pr.v1", "read");
    read["env"]["about"]["issue"] = json!(12);
    let mut test = headless_test();
    test["env"]["about"]["issue"] = json!(12);
    let mut close = close_at(&"a".repeat(40));
    close["env"]["about"] = json!({"repo":"hgl-ai","pr":2420});
    for sequence in [
        [&read, &test, &close],
        [&test, &close, &read],
        [&test, &read, &close],
    ] {
        let (_, c) = context();
        let p = Projector::default();
        replace_builder(&p, &c, true).await;
        let mut selected = false;
        for (i, event) in sequence.into_iter().enumerate() {
            selected |= event == &read;
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, event.clone(), 3 + i as u64).await;
                let task = get(&c, "task.hgl-ai.12").await;
                assert_eq!(task["pr"]["number"] == 2410, selected);
                if event == &test && !selected {
                    assert_eq!(task["state"]["for"], "test");
                } else {
                    assert_eq!(task["state"]["name"], "QUEUED");
                }
            }
        }
    }
}

#[tokio::test]
async fn headless_work_identified_by_progress_also_retires_on_close() {
    let (_, c) = context();
    let p = Projector::default();
    let test = headless_test();
    let mut progress = example("evt.tester.progress.v1", "suite-ends");
    progress["body"]["work"]["id"] = test["body"]["id"].clone();
    apply(&p, &c, progress, 1).await;
    apply(&p, &c, test, 2).await;
    let task = "task.hgl-ai.2448";
    assert_eq!(get(&c, task).await["state"]["for"], "test");
    let mut close = close_at(&"a".repeat(40));
    close["env"]["about"] = json!({"repo":"hgl-ai","pr":2420});
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, close.clone(), 3).await;
        assert_eq!(get(&c, task).await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn explicit_work_on_another_pr_tracks_the_run_but_not_its_wait() {
    for not_run in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut read = example("evt.forge.pr.v1", "read");
        read["env"]["about"]["issue"] = json!(2448);
        apply(&p, &c, read, 1).await;
        let mut start = example("evt.tester.run.v1", "custom-started");
        let mut progress = example("evt.tester.progress.v1", "suite-ends");
        let mut end = if not_run {
            let mut result = headless_test();
            result["body"]["id"] = start["body"]["run"].clone();
            result["env"]["about"]["issue"] = json!(2448);
            result
        } else {
            example("evt.tester.run.v1", "custom-ended")
        };
        for event in [&mut start, &mut progress, &mut end] {
            event["env"]["about"]["pr"] = json!(2420);
        }
        for (seq, event) in [(2, &start), (3, &progress), (4, &end)] {
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, event.clone(), seq).await;
                let task = get(&c, "task.hgl-ai.2448").await;
                assert_eq!(task["pr"]["number"], 2410);
                assert_eq!(
                    task["state"]["name"],
                    if seq == 4 { "QUEUED" } else { "TESTING" }
                );
                assert!(task.get("waits").is_none());
                if seq == 3 {
                    let item = &task["progress"][0];
                    assert_eq!(item["unit"], "tester");
                    assert_eq!(item["work"]["id"], start["body"]["run"]);
                    assert_eq!(item["fields"], progress["body"]["fields"]);
                } else {
                    assert!(task.get("progress").is_none());
                }
            }
        }
    }
}

#[tokio::test]
async fn explicit_work_on_another_pr_keeps_builder_progress_until_completion() {
    let (_, c) = context();
    let p = Projector::default();
    let mut read = example("evt.forge.pr.v1", "read");
    read["env"]["about"]["issue"] = json!(2448);
    apply(&p, &c, read, 1).await;
    let mut progress = example("evt.builder.progress.v1", "step-starts");
    progress["env"]["about"] = json!({"repo":"hgl-ai","pr":2420});
    let mut done = example("evt.builder.built.v1", "gate-pass-fresh");
    done["env"]["about"].as_object_mut().unwrap().remove("pr");
    progress["body"]["work"]["id"] = done["body"]["id"].clone();
    for (seq, event) in [(2, progress), (3, done)] {
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, event.clone(), seq).await;
            let task = get(&c, "task.hgl-ai.2448").await;
            assert_eq!(task["pr"]["number"], 2410);
            assert_eq!(
                task["state"]["name"],
                if seq == 2 { "BUILDING" } else { "QUEUED" }
            );
            assert_eq!(task.get("progress").is_some(), seq == 2);
        }
    }
}

#[tokio::test]
async fn a_soft_limit_warning_never_waits_for_allowance() {
    let key = "task.demo.12";
    let seat = |state: &str| {
        let mut v = example("evt.bridge.seat.v1", "bound");
        v["body"]["state"] = json!(state);
        v["body"]["host"] = json!("host-a");
        v["body"]["binding"]["host"] = json!("host-a");
        v["body"]["binding"]["number"] = json!(1);
        v["body"]["pending"] = json!([]);
        v
    };
    for warning in ["warning", "note-from-a-worker"] {
        let warning = example("evt.roles.limit.v2", warning);
        // The turn goes on, ends clean and reports Ready.
        let (_, c) = context();
        let p = Projector::default();
        let mut ready = ready(18, &"a".repeat(40));
        ready["env"]["about"]["issue"] = json!(12);
        ready["body"]["ready_authors"]["task"]["issue"] = json!(12);
        let events = [
            example("evt.bridge.turn.v2", "started"),
            warning.clone(),
            ready,
            example("evt.bridge.turn.v2", "ended"),
        ];
        for (event, seq) in events.into_iter().zip(1..) {
            apply(&p, &c, event, seq).await;
            if seq == 2 {
                assert_eq!(get(&c, key).await["state"]["name"], "CODING");
            }
        }
        assert_eq!(get(&c, key).await["state"]["for"], "review");
        assert_eq!(
            get(&c, "timeline.demo.12").await["rows"][1]["kind"],
            "evt.roles.limit"
        );

        // No later seat notice has a wait of the warning's to clear.
        for (state, name) in [("cleared", "QUEUED"), ("bound", "WAITING")] {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, warning.clone(), 1).await;
            apply(&p, &c, seat(state), 2).await;
            let task = get(&c, key).await;
            assert_eq!(task["state"]["name"], name);
            assert_ne!(task["state"]["for"], "allowance");
        }
    }
    // An idle seat has no work to block. An assignment to that seat does.
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, seat("limited"), 1).await;
    assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
    apply(&p, &c, seat("bound"), 2).await;
    assert_eq!(get(&c, key).await["state"]["for"], "turn");
    apply(&p, &c, seat("limited"), 3).await;
    assert_eq!(get(&c, key).await["state"]["for"], "allowance");
    apply(&p, &c, seat("idle"), 4).await;
    assert_eq!(get(&c, key).await["state"]["for"], "turn");
}

#[tokio::test]
async fn a_verdict_retires_its_seats_wait_however_the_seat_is_named() {
    let key = "task.demo.12";
    let forms = |name: &str| {
        [
            json!(name),
            json!({"kind":"control","name":name}),
            json!({"kind":"topic","name":name,"repo":"demo","issue":12}),
        ]
    };
    for (kind, verdict) in [
        ("signoff", example("evt.roles.signoff.v2", "v3-architect")),
        ("review", example("evt.roles.receipt.v2", "findings")),
    ] {
        let about = verdict["env"]["about"].clone();
        for addressed in forms("arch_1") {
            // A bare name comes in a decision, and parts in the bridge's notice.
            let asked = if addressed.is_string() {
                let mut v = decision(kind, 115924);
                v["body"]["to"] = addressed;
                v
            } else {
                let mut v = example("evt.bridge.note.v1", "taken");
                v["body"]["kind"] = json!(format!("note.{kind}"));
                v["body"]["seat"] = addressed;
                v
            };
            for (reviewer, other) in forms("arch_1").into_iter().zip(forms("arch-1")) {
                let (_, c) = context();
                let p = Projector::default();
                let mut asked = asked.clone();
                asked["env"]["about"] = about.clone();
                if kind == "review" {
                    apply(&p, &c, readied("demo", 12), 1).await;
                }
                apply(&p, &c, asked, 2).await;
                for (seq, seat, waits) in [(3, other, true), (4, reviewer, false)] {
                    let mut v = verdict.clone();
                    v["body"]["reviewer"] = seat;
                    apply(&p, &c, v, seq).await;
                    let state = &get(&c, key).await["state"];
                    assert_eq!(state["for"] == kind, waits, "{kind} {seq}: {state}");
                }
                assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
            }
        }
    }
}

fn stamped(mut v: Value, parts: Value) -> Value {
    v["env"].as_object_mut().unwrap().remove("seat");
    v["env"]["role"] = json!("implementor");
    v["env"]["seat_parts"] = parts;
    v
}

#[tokio::test]
async fn stamped_seat_parts_name_the_task_and_must_agree_with_it() {
    let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    let topic = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
    for parts in [worker, topic] {
        let (_, c) = context();
        let p = Projector::default();
        let mut blocked = stamped(example("evt.roles.blocked.v1", "blocked"), parts);
        for about in [
            json!({"repo":"demo","issue":13}),
            json!({"repo":"other","issue":12}),
            json!({"repo":"other"}),
        ] {
            blocked["env"]["about"] = about;
            assert_eq!(
                p.handle(&c, &msg(blocked.clone(), 1)).await,
                Handled::Refused("invalid event".into())
            );
        }
        assert!(picture(&c).await.is_empty());
        for (about, seq) in [(json!({}), 1), (json!({"repo":"demo","issue":12}), 2)] {
            blocked["env"]["about"] = about;
            apply(&p, &c, blocked.clone(), seq).await;
            let task = get(&c, "task.demo.12").await;
            assert_eq!(task["state"]["for"], "owner");
            assert_eq!(task["folded"]["place"], seq);
        }
    }
}

#[tokio::test]
async fn a_stamped_seat_must_be_the_seat_that_admits_the_note() {
    let turn = example("evt.bridge.turn.v2", "started");
    let seat = turn["body"]["seat"].clone();
    let mut other = seat.clone();
    other["role"] = json!("review");
    let (_, c) = context();
    let p = Projector::default();
    assert!(matches!(
        p.handle(&c, &msg(stamped(turn.clone(), other), 1)).await,
        Handled::Refused(_)
    ));
    apply(&p, &c, stamped(turn, seat), 1).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
}

fn bound(role: &str, name: &str) -> Value {
    let mut v = example("evt.bridge.seat.v1", "bound");
    v["body"]["seat"]["role"] = json!(role);
    v["body"]["role"] = json!(name);
    v
}

#[tokio::test]
async fn a_new_detail_keeps_the_start_of_the_same_wait() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let p = Projector::default();
    let key = "task.demo.12";
    let seat = bound("impl", "implementor");
    apply(&p, &c, seat.clone(), 1).await;
    let first = get(&c, key).await;
    assert_eq!(first["state"]["detail"], "assign");
    // The decision that bound the worker comes later and names its action.
    let mut sendback = example("evt.coordinator.decision.v2", "v3-assign-binds-a-worker");
    sendback["env"]["about"] = json!({"repo":"demo","issue":12});
    sendback["body"]["action"] = json!("sendback");
    for k in ["number", "host", "account", "model"] {
        sendback["body"]["binding"][k] = seat["body"]["binding"][k].clone();
    }
    sendback["body"]["binding"]["worker"] = seat["body"]["seat"].clone();
    clock.advance(chrono::Duration::minutes(5));
    apply(&p, &c, sendback, 2).await;
    let next = get(&c, key).await;
    for wait in [&next["state"], &next["waits"]] {
        assert_eq!(wait["detail"], "sendback");
        assert_eq!(wait["since"], first["state"]["since"]);
    }
    assert_eq!(next["state"]["place"], 1);
    let rows = get(&c, "timeline.demo.12").await["rows"].clone();
    assert_eq!(rows[0]["change"]["for"], "turn");
    assert!(rows[1].get("change").is_none());
    // Another reason is another wait, from its own event.
    clock.advance(chrono::Duration::minutes(5));
    let mut held = example("evt.bridge.seat.v1", "held");
    held["body"]["seat"] = seat["body"]["seat"].clone();
    held["body"]["host"] = seat["body"]["host"].clone();
    apply(&p, &c, held, 3).await;
    let held = get(&c, key).await;
    assert_eq!(held["state"]["for"], "hold");
    assert_eq!(held["state"]["place"], 3);
    assert_ne!(held["state"]["since"], first["state"]["since"]);
    assert_eq!(held["waits"]["since"], held["state"]["since"]);
}

#[tokio::test]
async fn a_binding_waits_for_what_its_role_does() {
    for (role, name, on, detail) in [
        ("impl", "implementor", "turn", "assign"),
        ("review", "reviewer", "review", "review"),
        ("review-final", "reviewer", "review", "review"),
        ("debug", "debugger", "turn", "debug"),
        ("test", "test-writer", "turn", "write-tests"),
        ("pin", "pin-updater", "turn", "pin"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut seat = bound(role, name);
        if role == "pin" {
            // The pin updater runs no model.
            for v in ["/body", "/body/binding"] {
                let fields = seat.pointer_mut(v).unwrap().as_object_mut().unwrap();
                fields.retain(|k, _| !matches!(k.as_str(), "account" | "model" | "family"));
            }
        }
        // Only a task with a Ready has something to review.
        if on == "review" {
            apply(&p, &c, readied("demo", 12), 1).await;
        }
        apply(&p, &c, seat, 2).await;
        let state = get(&c, "task.demo.12").await["state"].clone();
        assert_eq!(state["for"], on, "{role}");
        assert_eq!(state["detail"], detail, "{role}");
    }
}

fn args(line: &[&str]) -> Vec<String> {
    line.iter().map(|&arg| arg.into()).collect()
}

#[tokio::test]
async fn structured_output_keeps_each_string_whole_and_masks_secrets() {
    let (_, c) = context();
    let p = Projector::default();
    let secret = format!("ghp_{}", "a1".repeat(12));
    let long = "line \"one\" \\ 'two'\n\t\u{202e}\u{1f600}".repeat(400);
    let raw = format!("{long}{secret}");
    let kept = format!("{long}[redacted]");
    let mut comment = example("evt.forge.comment.v1", "created-with-text");
    comment["body"]["body"] = json!(raw);
    apply(&p, &c, comment, 1).await;
    let mut progress = example("evt.builder.progress.v1", "step-starts");
    progress["body"]["fields"][1]["value"] = json!(raw);
    apply(&p, &c, progress, 2).await;

    let shown = command::run(c.hub.as_ref(), &args(&["state", "get", "thread.demo.17"]))
        .await
        .unwrap();
    assert!(shown.value["value"]["comments"][0]["body"] == kept);
    // The text is the same JSON, with nothing that a terminal would act on.
    let printed: Value = serde_json::from_str(&shown.text).unwrap();
    assert!(printed == shown.value["value"]);
    assert!(!shown.text.contains('\u{202e}') && !shown.text.contains(&secret));

    let status = command::run(c.hub.as_ref(), &args(&["status"]))
        .await
        .unwrap();
    let tasks = status.value["tasks"].as_array().unwrap();
    assert!(
        tasks
            .iter()
            .any(|task| task["progress"][0]["fields"][1]["value"] == kept)
    );
    assert!(!status.text.contains('\u{202e}') && !status.text.contains(&secret));
}

#[tokio::test]
async fn an_override_asks_the_service_and_reports_its_one_answer() {
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_USAGE, exit_code_for};
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.*.override", &["operator"]);
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    apply(
        &Projector::default(),
        &c,
        example("evt.forge.pr.v1", "read"),
        1,
    )
    .await;
    let operator = bus.connect("operator");
    let rebuild = [
        "state",
        "override",
        "rebuild",
        "pr.hgl-ai.2410",
        "--reason",
        "a bad row",
    ];
    // Without an answer the outcome is unknown, and the id asks again.
    let line = args(&rebuild);
    let (lost, ()) = tokio::join!(command::run(&operator, &line), async {
        clock.advance(chrono::Duration::minutes(5));
    });
    let lost = lost.unwrap_err();
    assert_eq!(exit_code_for(&lost), EXIT_FAIL);
    let (why, id) = lost
        .to_string()
        .split_once("--id ")
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .unwrap();
    assert!(why.contains("unknown"), "{why}");
    assert!(hgl_ai_kit::hub::is_id(&id), "{id}");

    let service = hgl_ai_state::start(Arc::new(bus.connect("state")))
        .await
        .unwrap();
    let key = "doc.state.pr.hgl-ai.2410";
    let row = c.hub.doc_get(key).await.unwrap().unwrap();
    c.hub
        .doc_update(key, json!({"corrupt":true}), row.revision)
        .await
        .unwrap();
    let mut again = args(&rebuild);
    again.extend(args(&["--thread", "owner-1", "--id", "rebuild-1"]));
    for repeated in [false, true] {
        let done = command::run(&operator, &again).await.unwrap();
        assert_eq!(done.value["id"], "rebuild-1");
        assert_eq!(done.value["state"], "done");
        assert_eq!(done.value["repeated"] == true, repeated);
        assert_eq!(get(&c, "pr.hgl-ai.2410").await, row.value);
    }
    // The last two are targets of the second version of the request alone.
    for key in ["task.none.1", "thread.none.1", "timeline.none.1"] {
        let missing = ["override", "rebuild", key, "--reason", "x"];
        let refused = command::run(&operator, &args(&missing)).await.unwrap_err();
        assert_eq!(exit_code_for(&refused), EXIT_FAIL);
        let why = refused.to_string();
        assert!(why.contains("no events for that key"), "{why}");
    }
    service.stop().await.unwrap();

    // Nothing below is sent.
    for (line, code) in [
        (&["state", "override", "rebuild", "pr.a.1"][..], EXIT_USAGE),
        (
            &["state", "override", "merge", "x", "--reason", "y"],
            EXIT_USAGE,
        ),
        (&["state", "override", "skip", "x", "--reason"], EXIT_USAGE),
        (
            &[
                "state",
                "override",
                "rebuild",
                "thread.a.1.2",
                "--reason",
                "y",
            ],
            EXIT_FAIL,
        ),
    ] {
        let err = command::run(&operator, &args(line)).await.unwrap_err();
        assert_eq!(exit_code_for(&err), code, "{line:?}: {err}");
    }
    let ways = command::ways(&args(&["state", "override"])).unwrap();
    assert_eq!(ways.value, json!(["rebuild", "skip", "unskip"]));
    assert!(command::ways(&again).is_none());
}

// Work for PR 18 of demo at one head, which names the task it ran for.
fn work_at(issue: u64, head: &str) -> Value {
    let mut v = example("evt.builder.not_run.v1", "no-builder");
    v["env"]["about"] = json!({"repo":"demo","pr":18,"issue":issue,"head":head});
    v["body"]["repo"] = json!("demo");
    v["body"]["head"] = json!(head);
    v["body"]["id"] = json!(format!("20261219-0900{issue}-aaaaaa"));
    v
}
fn review_at(head: &str) -> Value {
    let mut v = example("evt.forge.review.v1", "changes-with-text");
    v["env"]["about"]["head"] = json!(head);
    v
}
async fn has_thread(c: &Ctx, issue: u64) -> bool {
    let key = format!("doc.state.thread.demo.{issue}");
    c.hub.doc_get(&key).await.unwrap().is_some()
}

#[tokio::test]
async fn work_at_another_head_cannot_claim_a_provisional_pr() {
    let (_, c) = context();
    let p = Projector::default();
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    // A review alone supplies the head, which Forge has yet to confirm.
    apply(&p, &c, review_at(&a), 1).await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, work_at(12, &b), 2).await;
        let pr = get(&c, "pr.demo.18").await;
        assert_eq!(pr["head"], a);
        assert!(pr.get("task").is_none());
        assert!(!has_thread(&c, 12).await);
    }
    // The same head still links, and so does a Ready that moves it.
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, work_at(17, &a), 3).await;
        assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 17);
        assert_eq!(get(&c, "thread.demo.17").await["reviews"][0]["id"], 45);
        assert!(!has_thread(&c, 12).await);
    }
    apply(&p, &c, ready_for(12, &b), 4).await;
    let pr = get(&c, "pr.demo.18").await;
    assert_eq!((&pr["head"], &pr["task"]["issue"]), (&json!(b), &json!(12)));
}

// Late deliveries at head A leave the closing head B, in the row and in
// discovery: work at A links nothing, and work at B still links its reviews.
async fn check_closing_head(p: &Projector, c: &Ctx, seq: u64, a: &str, b: &str) {
    for handler in [p, &Projector::default()] {
        apply(handler, c, work_at(12, a), seq).await;
        assert_eq!(get(c, "pr.demo.18").await["head"], b);
        assert!(!has_thread(c, 12).await);
    }
    for handler in [p, &Projector::default()] {
        apply(handler, c, work_at(17, b), seq + 1).await;
        assert_eq!(get(c, "pr.demo.18").await["head"], b);
        assert_eq!(get(c, "thread.demo.17").await["reviews"][0]["id"], 45);
        assert!(!has_thread(c, 12).await);
    }
}

#[tokio::test]
async fn late_deliveries_after_a_merge_keep_the_merged_head() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    for late in [
        forge_pr_at("opened", &a),
        forge_pr_at("opened-with-files", &a),
        forge_pr_at("synchronized", &a),
        forge_pr_at("synchronized-with-files", &a),
        forge_pr_at("read", &a),
        close_at(&a),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, forge_pr_at("opened", &b), 1).await;
        apply(&p, &c, review_at(&b), 2).await;
        apply(&p, &c, forge_pr_at("merged", &b), 3).await;
        apply(&p, &c, late, 4).await;
        check_closing_head(&p, &c, 5, &a, &b).await;
        assert_eq!(get(&c, "pr.demo.18").await["closed"], true);
    }
}

#[tokio::test]
async fn a_late_push_after_a_close_keeps_the_closing_head() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let push = |name: &str, head: &str, id: u64| {
        let mut v = forge_pr_at(name, head);
        v["body"]["push"] = json!(id);
        v
    };
    for (late, own) in [
        ("synchronized", false),
        ("synchronized-with-files", false),
        ("synchronized", true),
        ("synchronized-with-files", true),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, forge_pr_at("opened", &b), 1).await;
        apply(&p, &c, review_at(&b), 2).await;
        apply(&p, &c, close_at(&b), 3).await;
        apply(&p, &c, push(late, &a, 77), 4).await;
        if own {
            // The close outran this push of its own head.
            apply(&p, &c, push("synchronized", &b, 78), 5).await;
        }
        check_closing_head(&p, &c, 6, &a, &b).await;
        assert_eq!(get(&c, "pr.demo.18").await["closed"], true);

        // A reopen is still read, and then the comparison of that push. The
        // late push comes again and stays late.
        apply(&p, &c, forge_pr_at("read", &b), 8).await;
        let files = push("synchronized-with-files", &b, 78);
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, files.clone(), 9).await;
            let pr = get(&c, "pr.demo.18").await;
            assert!(pr.get("closed").is_none());
            assert_eq!(pr["head"], b);
            assert_eq!(pr["files"], files["body"]["files"]);
        }
        apply(&p, &c, push("synchronized-with-files", &a, 77), 10).await;
        assert_eq!(get(&c, "pr.demo.18").await["head"], b);
        // A reopen at a new head, and a push after it, still move the PR.
        apply(&p, &c, close_at(&b), 11).await;
        let next = "d".repeat(40);
        apply(&p, &c, forge_pr_at("opened", &next), 12).await;
        assert_eq!(get(&c, "pr.demo.18").await["head"], next);
        apply(&p, &c, push("synchronized", &a, 79), 13).await;
        assert_eq!(get(&c, "pr.demo.18").await["head"], a);
    }
}

const HELD: &str = "held by the pull request's label hold";
// The record as a detail: one line for a person, with its quote escaped.
const HELD_DETAIL: &str = r"held by the pull request\'s label hold";

// A status of demo#18 with a place in the queue. The named lines get the
// status given, and every other line holds.
fn landing_status(outcome: &str, lines: &[(&str, &str, &str)]) -> Value {
    let head = "a".repeat(40);
    let mut v = example("evt.lander.status.v1", "missing-gate");
    v["env"]["about"] = json!({"repo":"demo","pr":18,"head":head});
    v["body"]["repo"] = json!("demo");
    v["body"]["pr"] = json!(18);
    v["body"]["head"] = json!(head);
    v["body"]["outcome"] = json!(outcome);
    v["body"]["queue"] = json!({"place":1,"of":2});
    for line in v["body"]["lines"].as_array_mut().unwrap() {
        line["status"] = json!("holds");
        line["record"] = json!("ok");
        for (name, status, record) in lines {
            if line["name"] == *name {
                line["status"] = json!(status);
                line["record"] = json!(record);
            }
        }
    }
    v
}

#[tokio::test]
async fn default_rules_keep_review_and_landing_waits_with_independent_times() {
    use hgl_ai_kit::Hub;

    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();
    let p = Projector::default();
    let key = "task.demo.17";
    let head = "a".repeat(40);
    let mut pr = forge_pr_at("opened", &head);
    pr["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, pr, 1).await;
    let opened = get(&c, key).await;
    assert_eq!(opened["open_waits"], json!([]));
    assert!(opened.get("labels").is_none());

    clock.advance(chrono::Duration::minutes(1));
    apply(&p, &c, ready(18, &head), 2).await;
    let review = get(&c, key).await["waits"].clone();
    assert_eq!(review["on"], "review");

    clock.advance(chrono::Duration::minutes(1));
    let queued = landing_status("not_ready", &[("gate", "missing", "running")]);
    apply(&p, &c, queued.clone(), 3).await;
    let task = get(&c, key).await;
    let queue = task["open_waits"][1].clone();
    assert_eq!(task["state"]["for"], "review");
    assert_eq!(task["waits"], review);
    assert_eq!(task["open_waits"], json!([review, queue]));
    assert_eq!(queue["on"], "queue");
    assert_ne!(review["since"], queue["since"]);

    let mut labels = labelled(&["urgent-fix", "bug"]);
    labels["body"]["number"] = json!(17);
    clock.advance(chrono::Duration::minutes(1));
    apply(&Projector::default(), &c, labels, 4).await;
    let task = get(&c, key).await;
    assert_eq!(task["labels"], json!(["urgent-fix", "bug"]));
    assert_eq!(task["open_waits"], json!([review, queue]));
    apply(&p, &c, forge_pr_at("labelled", &head), 5).await;
    assert_eq!(get(&c, key).await["labels"], task["labels"]);

    let mut receipt = example("evt.roles.receipt.v2", "v3-review-final-of-x");
    receipt["env"]["about"] = queued["env"]["about"].clone();
    receipt["env"]["about"]["issue"] = json!(17);
    receipt["body"]["repo"] = json!("demo");
    receipt["body"]["pr"] = json!(18);
    receipt["body"]["head"] = json!(head);
    receipt["body"]["reviewer"] =
        json!({"kind":"worker","role":"review-final","repo":"demo","issue":17});
    clock.advance(chrono::Duration::minutes(1));
    apply(&p, &c, receipt, 6).await;
    let task = get(&c, key).await;
    assert_eq!(task["state"]["for"], "queue");
    assert_eq!(task["waits"]["on"], queue["on"]);
    assert_eq!(task["waits"]["since"], task["state"]["since"]);
    assert_ne!(task["waits"]["since"], queue["since"]);
    assert_eq!(task["open_waits"], json!([queue]));

    let mut removed = labelled(&[]);
    removed["body"]["number"] = json!(17);
    apply(&p, &c, removed, 7).await;
    assert_eq!(get(&c, key).await["labels"], json!([]));
}

#[tokio::test]
async fn a_task_keeps_each_gate_platform_wait_at_its_own_start() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let p = Projector::default();
    let mut gate = example("evt.builder.not_run.v1", "no-builder");
    let mut pr = example("evt.forge.pr.v1", "opened");
    pr["env"]["about"] = gate["env"]["about"].clone();
    pr["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, pr, 1).await;
    gate["body"]["base_sha"] = json!("b".repeat(40));
    apply(&p, &c, gate.clone(), 2).await;
    let key = "task.hgl-ai.17";
    let first = get(&c, key).await;
    let linux = first["open_waits"][0].clone();
    assert_eq!(linux["on"], "build");
    clock.advance(chrono::Duration::minutes(1));
    gate["body"]["id"] = json!("20261218-172959-aaaaaa");
    gate["body"]["platform"] = json!("macos");
    gate["body"]["reason"] = json!("no macOS builder");
    apply(&p, &c, gate, 3).await;
    let task = get(&c, key).await;
    let macos = task["open_waits"][1].clone();
    assert_eq!(macos["detail"], "no macOS builder");
    assert_ne!(macos["since"], linux["since"]);
    assert_eq!(task["open_waits"], json!([linux, macos]));
    assert_eq!(task["waits"], first["waits"]);
}

#[tokio::test]
async fn a_limited_reviewer_leaves_the_clean_tasks_landing_wait_in_force() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.17";
    let head = "a".repeat(40);
    let mut open = forge_pr_at("opened", &head);
    open["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, open, 1).await;
    apply(&p, &c, ready(18, &head), 2).await;

    let mut park = park_for("allowance");
    park["env"]["about"] = json!({"repo":"demo","issue":17,"pr":18,"head":head});
    park["body"]["rule"] = json!("ready-review");
    park["body"]["reason"] = json!("the review account has spent its allowance");
    let mut family = park.clone();
    family["body"]["for"] = json!("family");
    apply(&p, &c, family, 3).await;
    apply(&p, &c, park, 4).await;
    assert_waits(&get(&c, key).await, "allowance", "review account");

    let mut receipt = example("evt.roles.receipt.v2", "v3-review-final-of-x");
    receipt["env"]["about"] = json!({"repo":"demo","issue":17,"pr":18,"head":head});
    receipt["body"]["repo"] = json!("demo");
    receipt["body"]["pr"] = json!(18);
    receipt["body"]["head"] = json!(head);
    receipt["body"]["reviewer"] =
        json!({"kind":"worker","role":"review-final","repo":"demo","issue":17});
    apply(&p, &c, receipt.clone(), 5).await;
    assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");

    let mut limited = example("evt.bridge.seat.v1", "bound");
    limited["body"]["task"]["issue"] = json!(17);
    limited["body"]["seat"] = receipt["body"]["reviewer"].clone();
    limited["body"]["role"] = json!("reviewer");
    limited["body"]["state"] = json!("limited");
    limited["body"]["account"] = json!("claude-a");
    limited["body"]["binding"]["account"] = json!("claude-a");
    let queue = landing_status("not_ready", &[("gate", "missing", "running")]);
    let mut gate = example("evt.builder.not_run.v1", "no-builder");
    gate["env"]["about"] = queue["env"]["about"].clone();
    gate["body"]["repo"] = json!("demo");
    gate["body"]["head"] = json!(head);
    gate["body"]["base_sha"] = queue["body"]["main"].clone();
    apply(&p, &c, gate, 6).await;
    assert_waits(&get(&c, key).await, "build", "");
    apply(&p, &c, queue, 7).await;
    apply(&p, &c, limited.clone(), 8).await;
    assert_waits(&get(&c, key).await, "queue", "");

    let [start, end] = author_allowance_turn(&head);
    apply(&p, &c, start, 9).await;
    assert_eq!(get(&c, key).await["state"]["name"], "CODING");
    apply(&p, &c, ready(18, &head), 10).await;
    apply(&p, &c, receipt, 11).await;
    apply(&p, &c, end, 12).await;
    assert_waits(&get(&c, key).await, "queue", "");

    let reason = "no builder can run the landing gate";
    let mut outside_queue = landing_status("not_ready", &[("gate", "missing", reason)]);
    outside_queue["body"]
        .as_object_mut()
        .unwrap()
        .remove("queue");
    apply(&p, &c, outside_queue, 13).await;
    assert_waits(&get(&c, key).await, "change", reason);
    for opts in [&[][..], &["demo#17"]] {
        let shown = status(&c, opts).await.unwrap();
        assert!(shown.text.contains(reason), "{}", shown.text);
    }

    let record = "no build yet: it conflicts with #16, which is to land first";
    let clash = landing_status("not_ready", &[("gate", "missing", record)]);
    apply(&p, &c, clash, 14).await;
    assert_waits(&get(&c, key).await, "change", "conflict #16");
    for opts in [&["--for", "conflict"][..], &["demo#17"]] {
        let shown = status(&c, opts).await.unwrap();
        assert!(shown.text.contains(" conflict #16"), "{}", shown.text);
    }

    apply(&p, &c, close_at(&head), 15).await;
    let mut block = park_for("owner");
    block["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, block, 16).await;
    let before = get(&c, key).await;
    assert!(before.get("pr").is_none());
    assert_waits(&before, "owner", "dependency");
    apply(&Projector::default(), &c, limited, 17).await;
    assert_eq!(get(&c, key).await["state"], before["state"]);
}

/// hgl-ai#8098: only a decision that starts a wait replaces the one for a review allowance.
#[tokio::test]
async fn an_ignored_decision_leaves_the_wait_for_a_review_allowance() {
    let key = "task.demo.17";
    let head = "a".repeat(40);
    let on_pr = |mut event: Value| {
        event["env"]["about"] = json!({"repo":"demo","issue":17,"pr":18,"head":head});
        event
    };
    let mut asked = on_pr(example("evt.roles.blocked.v1", "blocked"));
    asked["env"]["about"]["ask"] = json!("q-0123abcd");
    let refused = on_pr(example("evt.roles.blocked.v1", "commit-refused"));
    let close = owner_override("close", "q-0123abcd", "done");
    let other = owner_override("close", "q-1234abcd", "done");
    let mut escalate = on_pr(park());
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(3);
    let question = |trigger| on_pr(coordinator_question(trigger));
    for (case, third, fourth, decision, ignored) in [
        ("closed question", &asked, &close, &escalate, true),
        ("open question", &asked, &other, &escalate, false),
        ("refused commit", &refused, &other, &escalate, true),
        ("older park", &question(3), &other, &question(2), true),
        ("newer park", &question(3), &other, &question(5), false),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut open = forge_pr_at("opened", &head);
        open["env"]["about"]["issue"] = json!(17);
        let mut allowance = on_pr(park_for("allowance"));
        allowance["body"]["rule"] = json!("ready-review");
        let before = [open, ready(18, &head), third.clone(), fourth.clone()];
        for (event, seq) in before.into_iter().chain([allowance]).zip(1..) {
            apply(&p, &c, event, seq).await;
        }
        let waiting = get(&c, key).await;
        assert_eq!(waiting["state"]["for"], "allowance", "{case}");
        // The same from a warm fold and from a replay.
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, decision.clone(), 6).await;
            let task = get(&c, key).await;
            if ignored {
                assert_eq!(task["state"], waiting["state"], "{case}");
                assert_eq!(task["open_waits"], waiting["open_waits"], "{case}");
            } else {
                let open = task["open_waits"].as_array().unwrap();
                assert!(open.iter().any(|w| w["on"] == "owner"), "{case}");
                assert!(open.iter().all(|w| w["on"] != "allowance"), "{case}");
            }
        }
    }
}

fn author_allowance_turn(head: &str) -> [Value; 2] {
    let [_, mut start, mut end] = worker_turn("assign", "coordinator").map(in_v3);
    for turn in [&mut start, &mut end] {
        turn["env"]["about"] = json!({"repo":"demo","issue":17,"pr":18,"head":head});
        for field in ["seat", "task", "target"] {
            turn["body"][field]["issue"] = json!(17);
        }
        turn["body"]["start_head"] = json!(head);
    }
    end["body"]["trigger"][0]["issue"] = json!(17);
    end["body"]["end_head"] = json!(head);
    end["body"]["phase"] = json!("failed");
    end["body"]["outcome"] = json!("failed");
    end["body"]["ending"] = json!({"kind":"allowance-spent","why":"account spent"});
    [start, end]
}

#[tokio::test]
async fn a_deferred_ready_does_not_discharge_a_later_author_turn() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.17";
    let (old, head) = ("a".repeat(40), "b".repeat(40));
    let mut open = forge_pr_at("opened-with-files", &old);
    open["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, open, 1).await;
    let [first, mut first_end] = author_allowance_turn(&old);
    first_end["body"]["ending"]["kind"] = json!("crashed");
    apply(&p, &c, first, 2).await;
    apply(&p, &c, ready(18, &head), 3).await;
    assert_eq!(get(&c, key).await["pr"]["head"], old);
    apply(&p, &c, first_end, 4).await;

    let [mut later, mut later_end] = author_allowance_turn(&head);
    let id = later["body"]["id"]
        .as_str()
        .unwrap()
        .replace("-1-1", "-1-2");
    later["body"]["id"] = json!(id);
    later_end["body"]["id"] = json!(id);
    later["env"]["about"]["head"] = json!(old);
    apply(&p, &c, later, 5).await;
    assert_eq!(get(&c, key).await["state"]["name"], "CODING");
    let mut push = forge_pr_at("synchronized-with-files", &head);
    push["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, push, 6).await;
    assert_eq!(get(&c, key).await["pr"]["head"], head);
    apply(&Projector::default(), &c, later_end, 7).await;
    assert_waits(&get(&c, key).await, "allowance", "");
}

#[tokio::test]
async fn a_held_landing_waits_on_the_hold_until_a_status_without_it() {
    let gate = ("gate", "missing", "not asked");
    let review = ("receipt", "missing", "no receipt");
    let held = ("holds", "fails", HELD);
    // The task's own wait for a review is there in each case.
    for (missing, on) in [(gate, "gate"), (review, "review")] {
        for outcome in ["fails", "not_ready"] {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, ready(18, &"a".repeat(40)), 1).await;
            assert_eq!(get(&c, "task.demo.17").await["state"]["for"], "review");
            let hold = landing_status(outcome, &[missing, held]);
            for handler in [&p, &Projector::default()] {
                apply(handler, &c, hold.clone(), 2).await;
                let task = get(&c, "task.demo.17").await;
                assert_eq!(task["state"]["name"], "WAITING");
                assert_eq!(task["state"]["for"], "hold");
                assert_eq!(task["state"]["detail"], HELD_DETAIL);
                assert_eq!(task["waits"]["on"], "hold");
                let pr = get(&c, "pr.demo.18").await;
                assert_eq!(pr["waits"]["on"], "hold");
                assert_eq!(pr["waits"]["detail"], HELD_DETAIL);
            }
            apply(&p, &c, landing_status("not_ready", &[missing]), 3).await;
            assert_eq!(get(&c, "task.demo.17").await["state"]["for"], "review");
            let pr = get(&c, "pr.demo.18").await;
            assert_eq!(pr["waits"]["on"], on);
            assert_eq!(pr["waits"]["detail"], missing.2);
        }
    }
}

#[tokio::test]
async fn a_queued_minimum_tier_waits_on_the_change_after_holds_and_conflicts() {
    let (_, c) = context();
    let p = Projector::default();
    let mut link = forge_pr_at("opened", &"a".repeat(40));
    link["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, link, 1).await;

    let summary = "PR tier 2 below minimum 3";
    let record = "PR tier 2 below minimum 3. Set the tier 3 label.";
    let tier = ("pull request", "missing", record);
    let held = ("holds", "fails", HELD);
    let clash = ("gate", "missing", "no build yet: it conflicts with #16");
    for (seq, lines, minimum, on, detail) in [
        (2, vec![tier], true, "change", record),
        (3, vec![tier, held], true, "hold", HELD_DETAIL),
        (4, vec![tier, clash], true, "change", "conflict #16"),
        (5, vec![tier], false, "queue", summary),
    ] {
        let mut status = landing_status("not_ready", &lines);
        status["body"]["summary"] = json!(summary);
        if minimum {
            status["body"]["minimum_tier"] = json!(3);
        }
        apply(&p, &c, status, seq).await;
        let task = get(&c, "task.demo.17").await;
        assert_eq!(task["open_waits"][0]["on"], on);
        assert_eq!(task["open_waits"][0]["detail"], detail);
    }
}

#[tokio::test]
async fn a_held_landing_goes_before_the_queue_but_an_unjudged_hold_does_not() {
    let (_, c) = context();
    let p = Projector::default();
    let gate = ("gate", "missing", "not asked");
    let mut link = forge_pr_at("opened", &"a".repeat(40));
    link["env"]["about"]["issue"] = json!(17);
    apply(&p, &c, link, 1).await;
    let mut seq = 1;
    for (line, task, pr) in [
        (("holds", "fails", HELD), "hold", "hold"),
        (("holds", "missing", "not judged"), "queue", "gate"),
        (("holds", "fails", HELD), "hold", "hold"),
        (("holds", "holds", "ok"), "queue", "gate"),
    ] {
        seq += 1;
        apply(&p, &c, landing_status("not_ready", &[gate, line]), seq).await;
        assert_eq!(get(&c, "task.demo.17").await["state"]["for"], task);
        assert_eq!(get(&c, "pr.demo.18").await["waits"]["on"], pr);
    }
}

#[tokio::test]
async fn a_held_landing_goes_before_a_gate_that_was_not_run() {
    let (_, c) = context();
    let p = Projector::default();
    let held = landing_status("not_ready", &[("holds", "fails", HELD)]);
    let mut attempt = example("evt.builder.not_run.v1", "no-builder");
    attempt["env"]["about"] = held["env"]["about"].clone();
    attempt["body"]["repo"] = json!("demo");
    attempt["body"]["head"] = held["body"]["head"].clone();
    attempt["body"]["base_sha"] = held["body"]["main"].clone();
    apply(&p, &c, ready(18, &"a".repeat(40)), 1).await;
    apply(&p, &c, held, 2).await;
    apply(&p, &c, attempt, 3).await;
    let pr = get(&c, "pr.demo.18").await;
    assert_eq!(pr["waits"]["on"], "hold");
    assert!(pr["waits"].get("result").is_none());
    assert_eq!(get(&c, "task.demo.17").await["state"]["for"], "hold");
    let gate = ("gate", "missing", "not run");
    apply(&p, &c, landing_status("not_ready", &[gate]), 4).await;
    let pr = get(&c, "pr.demo.18").await;
    assert_eq!(pr["waits"]["on"], "gate");
    assert_eq!(pr["waits"]["result"], "not-run");
}

// The coordinator's word on the report at this place, which it does not act on.
fn not_run_decision(task: (&str, u64), trigger: u64, reason: &str) -> Value {
    let mut v = example("evt.coordinator.decision.v2", "not-acted");
    v["env"]["about"] = json!({"repo":task.0,"issue":task.1});
    v["body"]["trigger"] = json!(trigger);
    v["body"]["rule"] = json!("not-run");
    v["body"]["action"] = json!("park");
    v["body"]["reason"] = json!(reason);
    v
}

#[tokio::test]
async fn a_workers_wait_says_that_its_build_was_not_run() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.7";
    let report = example("evt.builder.not_run.v1", "ready-worker");
    let why = "nothing runs: build b-1 was not run (no builder); it is asked for again";
    let task = ("demo", 7);
    apply(&p, &c, report.clone(), 1).await;
    let before = get(&c, key).await["state"].clone();
    assert_eq!(before["detail"], report["body"]["reason"]);
    // The word on another report is not of this wait.
    apply(&p, &c, not_run_decision(task, 9, "nothing runs: other"), 2).await;
    assert_eq!(get(&c, key).await["state"], before);
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, not_run_decision(task, 1, why), 3).await;
        let row = get(&c, key).await;
        assert_eq!(row["state"]["for"], "build");
        assert_eq!(row["state"]["detail"], why);
        assert_eq!(row["waits"]["detail"], why);
        // The same wait goes on.
        assert_eq!(row["state"]["since"], before["since"]);
        assert_eq!(row["state"]["place"], before["place"]);
    }
    let shown = command::run(c.hub.as_ref(), &args(&["status", "demo#7"]))
        .await
        .unwrap();
    assert!(shown.text.contains(why), "{}", shown.text);
    // A newer report begins the wait anew, and an old word cannot return.
    let mut newer = report;
    newer["body"]["id"] = json!("20261220-110000-ab0099");
    newer["body"]["reason"] = json!("the disk is full");
    apply(&p, &c, newer, 4).await;
    apply(&p, &c, not_run_decision(task, 1, why), 5).await;
    assert_eq!(get(&c, key).await["state"]["detail"], "the disk is full");
}

const HELD_ASSIGN: &str = r#"an "assign" waits behind an unanswered ask"#;

fn seat_seven(role: &str) -> Value {
    json!({"kind":"worker","role":role,"repo":"demo","issue":7})
}

/// The operator's `assign` for a worker of demo#7 that is already bound.
fn assign_seven(role: &str, id: &str, seq: u64) -> Value {
    let mut v = example(
        "evt.coordinator.decision.v2",
        "v3-sendback-to-a-bound-worker",
    );
    v["env"]["id"] = json!(format!("route-{id}"));
    v["env"]["about"] = json!({"repo":"demo","issue":7});
    v["body"]["action"] = json!("assign");
    v["body"]["worker"] = seat_seven(role);
    v["body"]["note"]["id"] = json!(id);
    v["body"]["note"]["seq"] = json!(seq);
    v
}

/// The bridge's word on the implementor of demo#7.
fn bridge_seven(state: &str) -> Value {
    let mut v = example("evt.bridge.seat.v1", "idle");
    v["env"]["id"] = json!(format!("seat-seven-{state}"));
    v["body"]["seat"] = seat_seven("impl");
    v["body"]["task"]["issue"] = json!(7);
    v["body"]["state"] = json!(state);
    v
}

/// The implementor's report of a test run or a build that was not run.
fn not_run_seven(on: &str, reason: &str) -> Value {
    let mut v = if on == "test" {
        example("evt.tester.not_run.v1", "custom-topic")
    } else {
        example("evt.builder.not_run.v1", "ready-worker")
    };
    v["body"]["notify_parts"] = seat_seven("impl");
    v["body"]["reason"] = json!(reason);
    v
}

/// The start and the end of the turn that `assign-more` began.
fn assign_turn_seven() -> [Value; 2] {
    let [_, start, end] = worker_turn("assign", "coordinator");
    [start, end].map(|mut v| {
        v["env"]["about"] = json!({"repo":"demo","issue":7});
        v["body"]["seat"] = seat_seven("impl");
        v["body"]["target"]["issue"] = json!(7);
        v["body"]["task"]["issue"] = json!(7);
        v["body"]["notes"][0]["id"] = json!("assign-more");
        v["body"]["notes"][0]["seq"] = json!(122);
        if v["body"]["phase"] == "started" {
            v["body"]["note"]["seq"] = json!(122);
        } else {
            v["body"]["trigger"][0]["seq"] = json!(122);
            v["body"]["trigger"][0]["issue"] = json!(7);
        }
        v
    })
}

async fn status_seven(c: &Ctx) -> String {
    let shown = command::run(c.hub.as_ref(), &args(&["status"]))
        .await
        .unwrap();
    let mut lines = shown.text.lines();
    lines.find(|l| l.starts_with("demo#7 ")).unwrap().to_owned()
}

// hgl-ai#4213: only `WAITING test` was shown, and the operator's step was not.
#[tokio::test]
async fn an_assign_behind_an_unanswered_ask_is_shown() {
    let key = "task.demo.7";
    for on in ["test", "build"] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, bridge_seven("waiting"), 1).await;
        apply(&p, &c, not_run_seven(on, "no room"), 2).await;
        let alone = get(&c, key).await;
        let alone_line = status_seven(&c).await;
        assert_eq!(alone["state"]["for"], on);
        assert_eq!(alone["waits"]["detail"], "no room");
        assert!(!alone_line.contains("assign"), "{alone_line}");
        // The ask of one seat holds no note of another.
        apply(&p, &c, assign_seven("review", "assign-other", 121), 3).await;
        assert_eq!(get(&c, key).await["waits"], alone["waits"]);

        for handler in [&p, &Projector::default()] {
            apply(handler, &c, assign_seven("impl", "assign-more", 122), 4).await;
            let task = get(&c, key).await;
            // The same wait goes on, with its reason.
            assert_eq!(task["state"], alone["state"]);
            assert_eq!(task["waits"]["detail"], HELD_ASSIGN);
            assert_eq!(task["waits"]["on"], on);
            assert_eq!(task["waits"]["since"], alone["waits"]["since"]);
            let line = status_seven(&c).await;
            assert!(line.contains(&format!(" {on} (assign waits)")), "{line}");
        }

        // With the note gone, the ask is shown as it was.
        let mut dropped = example("evt.bridge.note.v1", "ended-drop-cleared");
        dropped["env"]["about"]["issue"] = json!(7);
        dropped["body"]["task"]["issue"] = json!(7);
        dropped["body"]["seat"] = seat_seven("impl");
        dropped["body"]["note"] = json!("assign-more");
        dropped["body"]["kind"] = json!("note.assign");
        apply(&p, &c, dropped, 5).await;
        let task = get(&c, key).await;
        assert_eq!(task["state"], alone["state"]);
        assert_eq!(task["waits"], alone["waits"]);
        assert_eq!(status_seven(&c).await, alone_line);
    }
}

#[tokio::test]
async fn an_assign_behind_an_ask_with_no_report_yet_is_shown() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.7";
    apply(&p, &c, assign_seven("impl", "assign-more", 122), 1).await;
    let before = get(&c, key).await;
    assert_eq!(before["waits"]["detail"], "assign");
    let line = status_seven(&c).await;
    assert!(!line.contains("(assign waits)"), "{line}");
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, bridge_seven("waiting"), 2).await;
        let task = get(&c, key).await;
        assert_eq!(task["state"], before["state"]);
        assert_eq!(task["waits"]["detail"], HELD_ASSIGN);
        let line = status_seven(&c).await;
        assert!(line.contains(" turn (assign waits)"), "{line}");
    }
    // The ask has its answer: the assign waits for its turn alone.
    apply(&p, &c, bridge_seven("idle"), 3).await;
    assert_eq!(get(&c, key).await["waits"], before["waits"]);
}

#[tokio::test]
async fn an_admitted_assign_ends_the_asks_that_can_have_no_answer() {
    for on in ["test", "build"] {
        let (_, c) = context();
        let p = Projector::default();
        let key = "task.demo.7";
        apply(&p, &c, bridge_seven("waiting"), 1).await;
        apply(&p, &c, not_run_seven(on, "ended by operator"), 2).await;
        apply(&p, &c, assign_seven("impl", "assign-more", 122), 3).await;
        let [start, end] = assign_turn_seven();
        apply(&p, &c, start, 4).await;
        assert_eq!(get(&c, key).await["state"]["name"], "CODING");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, end.clone(), 5).await;
            let task = get(&c, key).await;
            assert_ne!(task["state"]["for"], on, "{}", task["state"]);
            assert!(task.get("waits").is_none(), "{}", task["waits"]);
        }
        // Nothing holds the next one.
        apply(&p, &c, bridge_seven("idle"), 6).await;
        apply(&p, &c, assign_seven("impl", "assign-again", 123), 7).await;
        let task = get(&c, key).await;
        assert_eq!(task["state"]["for"], "turn");
        assert_eq!(task["waits"]["detail"], "assign");
        let line = status_seven(&c).await;
        assert!(!line.contains("(assign waits)"), "{line}");
    }
}

/// A report of demo#7 with an ID of its own for the event, the work and the ask.
fn report_seven(on: &str, work: &str, ask: &str) -> Value {
    let mut v = not_run_seven(on, "no room");
    v["env"]["id"] = json!(format!("report-{work}"));
    v["env"]["about"]["ask"] = json!(ask);
    v["body"]["id"] = json!(work);
    v
}

// The bridge reads the record of the work, which is final before its event. The
// time in an ID proves nothing: one is of the second in which the turn starts,
// and the retry, which does not name what it retries, is from after it.
#[tokio::test]
async fn a_report_after_the_turn_that_ended_its_ask_starts_no_wait() {
    let key = "task.demo.7";
    for on in ["test", "build"] {
        let first = report_seven(on, "20261219-083000-ab0001", "ended-ask");
        let again = report_seven(on, "20261219-083001-ab0002", "ended-ask");
        for reports in [[&first, &again], [&again, &first]] {
            let [start, end] = assign_turn_seven();
            let mut end_idle = end.clone();
            end_idle["body"]["idle"] = json!({});
            // The seat says `idle`, or the end of the turn does. Then the seat
            // can state another cause, before that end or after it.
            for says_idle in [
                vec![end, bridge_seven("idle")],
                vec![end_idle.clone()],
                vec![end_idle.clone(), bridge_seven("stopped")],
                vec![bridge_seven("stopped"), end_idle],
            ] {
                // How many of the reports come before the last of these.
                for early in 0..=2 {
                    let (_, c) = context();
                    let p = Projector::default();
                    let mut events = vec![
                        bridge_seven("waiting"),
                        assign_seven("impl", "assign-more", 122),
                        start.clone(),
                    ];
                    let (last, before) = says_idle.split_last().unwrap();
                    events.extend_from_slice(before);
                    events.extend(reports[..early].iter().map(|v| (*v).clone()));
                    events.push(last.clone());
                    events.extend(reports[early..].iter().map(|v| (*v).clone()));
                    let mut seq = 0;
                    for event in events {
                        seq += 1;
                        apply(&p, &c, event, seq).await;
                    }
                    let task = get(&c, key).await;
                    assert_eq!(task["state"]["name"], "QUEUED", "{}", task["state"]);
                    assert!(task.get("waits").is_none(), "{}", task["waits"]);
                    // The next assign inherits nothing, also after a restart.
                    let next = assign_seven("impl", "assign-again", 123);
                    apply(&Projector::default(), &c, next, seq + 1).await;
                    let task = get(&c, key).await;
                    assert_eq!(task["state"]["for"], "turn");
                    assert_eq!(task["waits"]["detail"], "assign");
                }
            }
        }
    }
}

#[tokio::test]
async fn an_ask_of_the_turn_that_an_assign_began_waits_for_its_answer() {
    for on in ["test", "build"] {
        // Its report comes during the turn, before the bridge says `waiting`,
        // or after that.
        for at in 3..=5 {
            let (_, c) = context();
            let p = Projector::default();
            let [start, end] = assign_turn_seven();
            let mut events = vec![
                bridge_seven("idle"),
                assign_seven("impl", "assign-more", 122),
                start,
                end,
                bridge_seven("waiting"),
            ];
            let report = report_seven(on, "20261219-083000-ab0003", "asked-in-the-turn");
            events.insert(at, report);
            for (seq, event) in (1..).zip(events) {
                apply(&p, &c, event, seq).await;
            }
            let task = get(&c, "task.demo.7").await;
            assert_eq!(task["state"]["name"], "WAITING");
            assert_eq!(task["state"]["for"], on);
            assert_eq!(task["state"]["detail"], "no room");
        }
    }
}

// The contract has a reader refuse `idle` on any turn but a worker's clean end
// that names a note.
#[tokio::test]
async fn an_idle_that_a_turn_cannot_state_is_refused_and_ends_no_wait() {
    let [start, end] = assign_turn_seven();
    let with = |event: &Value, field: &str, value: Value| {
        let mut v = event.clone();
        v["body"]["idle"] = json!({});
        v["body"][field] = value;
        v
    };
    let mut no_note = with(&end, "notes", json!([]));
    no_note["body"]["trigger"] = json!([]);
    let topic = json!({"kind":"topic","name":"designer","repo":"demo","issue":7});
    let mut crashed = with(&end, "phase", json!("failed"));
    crashed["body"]["outcome"] = json!("failed");
    crashed["body"]["ending"] = json!({"kind":"crashed","exit":1});
    for (case, mut bad) in [
        ("blocked", with(&end, "outcome", json!("blocked"))),
        ("failed", with(&end, "phase", json!("failed"))),
        ("crashed", crashed),
        ("started", with(&start, "phase", json!("started"))),
        ("topic", with(&end, "seat", topic)),
        ("no note", no_note),
    ] {
        bad["env"]["id"] = json!("bad-idle");
        // It comes now, or an older build of this unit put it in the index.
        for indexed in [false, true] {
            let (_, c) = context();
            let mut p = Projector::default();
            let report = report_seven("test", "20261219-083000-ab0003", "asked-in-the-turn");
            apply(&p, &c, assign_seven("impl", "assign-more", 122), 1).await;
            apply(&p, &c, start.clone(), 2).await;
            apply(&p, &c, report, 3).await;
            if indexed {
                c.hub
                    .doc_create(
                        "doc.state.event.00000000000000000004",
                        json!({"message":msg(bad.clone(), 4).to_json()}),
                    )
                    .await
                    .unwrap();
                // It has no picture, so it reads the whole index.
                p = Projector::default();
            } else {
                refuse(&p, &c, bad.clone(), 4, case).await;
            }
            apply(&p, &c, end.clone(), 5).await;
            apply(&p, &c, bridge_seven("waiting"), 6).await;
            let state = get(&c, "task.demo.7").await["state"].clone();
            assert_eq!(state["for"], "test", "{case}, indexed {indexed}: {state}");
            assert_eq!(state["detail"], "no room", "{case}, indexed {indexed}");
        }
    }
}

#[tokio::test]
async fn a_reason_with_the_words_of_the_marker_neither_shows_nor_hides_it() {
    for reason in [
        HELD_ASSIGN.to_owned(),
        HELD_ASSIGN.replace('"', ""),
        format!("{HELD_ASSIGN}; see log"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let key = "task.demo.7";
        apply(&p, &c, bridge_seven("waiting"), 1).await;
        apply(&p, &c, not_run_seven("test", &reason), 2).await;
        let shown = reason.replace('"', "\\\"");
        assert_eq!(get(&c, key).await["state"]["detail"], shown);
        let line = status_seven(&c).await;
        assert!(!line.contains("(assign waits)"), "{line}");
        apply(&p, &c, assign_seven("impl", "assign-more", 122), 3).await;
        let task = get(&c, key).await;
        assert_eq!(task["state"]["detail"], shown);
        assert_eq!(task["waits"]["detail"], HELD_ASSIGN);
        let line = status_seven(&c).await;
        assert!(line.contains(" test (assign waits)"), "{line}");
    }
}

#[tokio::test]
async fn a_landing_says_that_its_gate_was_not_run() {
    for platform in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let key = "task.demo.17";
        let status = landing_status("not_ready", &[("gate", "missing", "not asked")]);
        let about = status["env"]["about"].clone();
        let mut link = forge_pr_at("opened", &"a".repeat(40));
        link["env"]["about"]["issue"] = json!(17);
        apply(&p, &c, link, 1).await;
        let mut refused = example("evt.lander.refused.v1", "not-run");
        refused["env"]["about"] = about.clone();
        refused["body"]["main"] = status["body"]["main"].clone();
        refused["body"]["line"] = json!("demo#18: build not run: no builder BLOCKED");
        if platform {
            // The gate's own report gives the task a wait of its own.
            let mut gate = example("evt.builder.not_run.v1", "no-builder");
            gate["env"]["about"] = about;
            gate["body"]["repo"] = json!("demo");
            gate["body"]["head"] = status["body"]["head"].clone();
            gate["body"]["base_sha"] = status["body"]["main"].clone();
            apply(&p, &c, gate, 2).await;
        }
        apply(&p, &c, refused.clone(), 3).await;
        let state = get(&c, key).await["state"].clone();
        assert_eq!(state["for"], "build");
        assert_eq!(state["detail"], refused["body"]["line"]);
        let why = "nothing runs: the gate was not run (no builder); it is asked for again";
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, not_run_decision(("demo", 17), 3, why), 4).await;
            let state = get(&c, key).await["state"].clone();
            assert_eq!(state["for"], "build");
            assert_eq!(state["detail"], why);
        }
        // The lander's next status ends that wait, and the old word with it.
        let hold = landing_status("not_ready", &[("holds", "fails", HELD)]);
        apply(&p, &c, hold, 5).await;
        apply(&p, &c, not_run_decision(("demo", 17), 3, why), 6).await;
        assert_eq!(get(&c, key).await["state"]["detail"], HELD_DETAIL);
    }
}

#[tokio::test]
async fn a_refused_landing_names_a_clash_with_main() {
    let clash = "demo#18: the head conflicts with main CONFLICT";
    let long = format!("{clash} {}", "x".repeat(300));
    let other = "demo#18: not landed BLOCKED";
    for (kind, failure, line, detail) in [
        ("CONFLICT", "blocked", clash, clash),
        ("CONFLICT", "blocked", long.as_str(), clash),
        ("BLOCKED", "blocked", other, "blocked"),
        ("BLOCKED", "unresolved", other, "unresolved"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let head = "a".repeat(40);
        let mut link = forge_pr_at("opened", &head);
        link["env"]["about"]["issue"] = json!(17);
        apply(&p, &c, link, 1).await;
        let mut refused = example("evt.lander.refused.v1", "unresolved");
        refused["env"]["about"] = json!({"repo":"demo","pr":18,"head":head});
        refused["body"]["kind"] = json!(kind);
        refused["body"]["failure"] = json!(failure);
        refused["body"]["line"] = json!(line);
        apply(&p, &c, refused, 2).await;
        let state = get(&c, "task.demo.17").await["state"].clone();
        assert_eq!(state["for"], "change");
        let shown = state["detail"].as_str().unwrap();
        if line.len() > 200 {
            assert!(shown.starts_with(detail), "{shown}");
            assert!(shown.len() <= 200, "{shown}");
        } else {
            assert_eq!(shown, detail);
        }
    }
}

// A close as the bridge states it: the first turn admits the closure, and a
// run again names no note in either half.
fn close_turn(topic: bool, kind: &str, phase: &str, run: u64, again: bool) -> Value {
    let half = if phase == "started" { phase } else { "ended" };
    let mut turn = example("evt.bridge.turn.v2", half);
    let env = turn["env"].as_object_mut().unwrap();
    env.remove("seat");
    env.remove("role");
    let b = turn["body"].as_object_mut().unwrap();
    b["phase"] = json!(phase);
    for field in [
        "note",
        "trigger",
        "actions",
        "files_changed",
        "start_head",
        "end_head",
        "forge_has",
    ] {
        b.remove(field);
    }
    b["id"] = json!(format!("20261219T08300{run}Z-host-a-close-{run}"));
    b["started_at"] = json!(format!("20261219T08300{run}Z"));
    b["can_write"] = json!(false);
    b["notes"] = if again {
        json!([])
    } else {
        json!([{"id":"closure","seq":115930,"kind":kind,"from":"coordinator"}])
    };
    if topic {
        b["seat"] = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
        b["role"] = json!("designer");
        b["target"] = json!({"kind":"inbox"});
    } else {
        b["family"] = Value::Null;
        for field in ["runtime", "model", "account"] {
            b.remove(field);
        }
    }
    match phase {
        "ended" => b["outcome"] = json!(if again { "clean" } else { "busy" }),
        "failed" => {
            b["outcome"] = json!("failed");
            b.insert("ending".into(), json!({"kind":"restart"}));
        }
        _ => {}
    }
    turn
}

async fn refuse(p: &Projector, c: &Ctx, v: Value, seq: u64, case: &str) {
    let handled = p.handle(c, &msg(v, seq)).await;
    assert!(
        matches!(handled, Handled::Refused(_)),
        "{case}: {handled:?}"
    );
}

#[tokio::test]
async fn a_close_run_again_is_the_same_close_live_on_replay_and_after_a_cut() {
    for topic in [false, true] {
        for kind in ["landed", "closed"] {
            let close = |phase, run, again| close_turn(topic, kind, phase, run, again);
            let events = [
                close("started", 1, false),
                close("ended", 1, false),
                // A restart cuts the first run again, and the next one ends.
                close("started", 2, true),
                close("failed", 2, true),
                close("started", 3, true),
                close("ended", 3, true),
            ];
            let seat = if topic {
                "seat.topic.designer.demo.12"
            } else {
                "seat.worker.impl.demo.12"
            };
            for restart in [false, true] {
                let (_, c) = context();
                let mut p = Projector::default();
                // The binding completes the worker's record.
                let mut bound = example("evt.bridge.seat.v1", "bound");
                bound["body"]["host"] = json!("host-a");
                bound["body"]["binding"]["host"] = json!("host-a");
                bound["body"]["binding"]["number"] = json!(1);
                apply(&p, &c, bound, 1).await;
                let mut first = Value::Null;
                for (i, event) in events.iter().enumerate() {
                    if restart {
                        p = Projector::default();
                    }
                    apply(&p, &c, event.clone(), i as u64 + 2).await;
                    let state = if i % 2 == 0 { "busy" } else { "idle" };
                    assert_eq!(get(&c, seat).await["state"], state, "{kind} {i}");
                    let task = get(&c, "task.demo.12").await;
                    let admitted = json!([task["last"], task["seats"], task["pending"]]);
                    if i < 2 {
                        // The first run's two halves admit the closure.
                        first = admitted;
                    } else {
                        assert_eq!(admitted, first, "{kind} {i}");
                    }
                }
                let live = picture(&c).await;
                // A cold projector folds the whole index again.
                let last = events.len() as u64 + 1;
                apply(&Projector::default(), &c, events[5].clone(), last).await;
                assert_eq!(picture(&c).await, live);
            }
        }
    }
}

#[tokio::test]
async fn a_start_with_no_note_that_repeats_no_close_is_refused() {
    for topic in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let again = close_turn(topic, "landed", "started", 2, true);
        refuse(&p, &c, again.clone(), 1, "no close before it").await;
        // An admission that closes nothing.
        let work = close_turn(topic, "answer", "started", 1, false);
        apply(&p, &c, work, 1).await;
        refuse(&p, &c, again.clone(), 2, "after other work").await;
        let mut closure = close_turn(topic, "landed", "started", 3, false);
        closure["body"]["notes"][0]["id"] = json!("closure-b");
        closure["body"]["notes"][0]["seq"] = json!(115931);
        apply(&p, &c, closure, 2).await;
        for (field, value) in [
            ("can_write", json!(true)),
            ("from_turn", json!("owing")),
            (
                "note",
                json!({"seq":115931,"kind":"landed","from":"coordinator"}),
            ),
        ] {
            let mut other = again.clone();
            other["body"][field] = value;
            refuse(&p, &c, other, 3, field).await;
        }
        if topic {
            // Only an implementor's turn has an override as its cause.
            let mut other = again.clone();
            other["body"]["override"] = json!("request");
            refuse(&p, &c, other, 3, "override").await;
        }
        // Another seat of the task has no close of its own.
        let other = close_turn(!topic, "landed", "started", 2, true);
        refuse(&p, &c, other, 3, "another seat").await;
        // The end of a run again cannot admit the closure a second time.
        apply(&p, &c, again, 3).await;
        let mut end = close_turn(topic, "landed", "ended", 2, false);
        end["body"]["notes"][0]["id"] = json!("closure-b");
        end["body"]["notes"][0]["seq"] = json!(115931);
        refuse(&p, &c, end, 4, "second admission").await;
    }
}

// The turn of a `ready` override as the bridge states it: no note in either half.
fn ready_override(phase: &str) -> Value {
    let mut turn = example("evt.bridge.turn.v3", "ready-override-ended");
    if phase == "started" {
        let b = turn["body"].as_object_mut().unwrap();
        b["phase"] = json!(phase);
        for field in [
            "ended_at",
            "duration_ms",
            "outcome",
            "actions",
            "files_changed",
        ] {
            b.remove(field);
        }
    }
    turn
}

#[tokio::test]
async fn a_ready_override_starts_and_ends_its_turn_with_no_note() {
    for restart in [false, true] {
        let (_, c) = context();
        let mut p = Projector::default();
        // The turn runs no model: the binding completes the worker's record.
        let mut bound = example("evt.bridge.seat.v1", "bound");
        bound["body"]["host"] = json!("host-a");
        bound["body"]["seat"]["issue"] = json!(24);
        bound["body"]["task"]["issue"] = json!(24);
        bound["body"]["binding"]["host"] = json!("host-a");
        bound["body"]["binding"]["number"] = json!(1);
        apply(&p, &c, bound, 1).await;
        apply(&p, &c, ready_override("started"), 2).await;
        let seat = get(&c, "seat.worker.impl.demo.24").await;
        assert_eq!(seat["state"], "busy");
        assert_eq!(seat["turn"]["started_at"], "20261219T130000Z");
        if restart {
            p = Projector::default();
        }
        apply(&p, &c, ready_override("ended"), 3).await;
        let seat = get(&c, "seat.worker.impl.demo.24").await;
        assert_eq!(seat["state"], "idle");
        assert!(seat.get("turn").is_none());
        // Neither half admits anything.
        assert!(get(&c, "task.demo.24").await.get("last").is_none());
        let live = picture(&c).await;
        // A cold projector folds the whole index again.
        apply(&Projector::default(), &c, ready_override("ended"), 3).await;
        assert_eq!(picture(&c).await, live);
    }
}

#[tokio::test]
async fn a_start_with_no_note_that_no_ready_override_explains_is_refused() {
    let (_, c) = context();
    let p = Projector::default();
    let start = ready_override("started");
    let mut bare = start.clone();
    bare["body"].as_object_mut().unwrap().remove("override");
    refuse(&p, &c, bare, 1, "no override").await;
    for (field, value) in [
        ("can_write", json!(true)),
        ("family", json!("claude")),
        ("from_turn", json!("owing")),
        ("role", json!("reviewer")),
        (
            "note",
            json!({"seq":115931,"kind":"assign","from":"coordinator"}),
        ),
        (
            "notes",
            json!([{"id":"note-a","seq":115931,"kind":"assign","from":"coordinator"}]),
        ),
    ] {
        let mut other = start.clone();
        other["body"][field] = value;
        refuse(&p, &c, other, 1, field).await;
    }
    let mut reviewer = start.clone();
    reviewer["body"]["seat"]["role"] = json!("review");
    refuse(&p, &c, reviewer, 1, "another worker").await;
    apply(&p, &c, start, 1).await;
}

// A wrong-branch Ready mend turn as the bridge states it: no note in either half.
fn mend_turn(phase: &str) -> Value {
    let mut turn = example("evt.bridge.turn.v3", "failed-mend");
    turn["env"]["id"] = json!(format!("evt-mend-{phase}"));
    let b = turn["body"].as_object_mut().unwrap();
    b["phase"] = json!(phase);
    match phase {
        "started" => {
            for field in [
                "ended_at",
                "outcome",
                "ending",
                "end_head",
                "forge_has",
                "error",
                "ready_refused",
            ] {
                b.remove(field);
            }
        }
        "ended" => {
            for field in ["ending", "error", "ready_refused"] {
                b.remove(field);
            }
            b.insert("duration_ms".into(), json!(60000));
            b["outcome"] = json!("clean");
        }
        "failed" => {}
        _ => unreachable!("{phase}"),
    }
    turn
}

#[tokio::test]
async fn a_mend_starts_and_ends_its_turn_with_no_note() {
    for end_phase in ["ended", "failed"] {
        for restart in [false, true] {
            let (_, c) = context();
            let mut p = Projector::default();
            // The turn runs no model: the binding completes the worker's record.
            let mut bound = example("evt.bridge.seat.v1", "bound");
            bound["body"]["host"] = json!("host-a");
            bound["body"]["binding"]["host"] = json!("host-a");
            bound["body"]["binding"]["number"] = json!(1);
            apply(&p, &c, bound, 1).await;
            // Accepted without any prior task closure on the seat.
            apply(&p, &c, mend_turn("started"), 2).await;
            let seat = get(&c, "seat.worker.impl.demo.12").await;
            assert_eq!(seat["state"], "busy", "{end_phase} restart={restart}");
            assert_eq!(seat["turn"]["started_at"], "20261219T091000Z");
            if restart {
                p = Projector::default();
            }
            apply(&p, &c, mend_turn(end_phase), 3).await;
            let seat = get(&c, "seat.worker.impl.demo.12").await;
            assert_eq!(seat["state"], "idle", "{end_phase} restart={restart}");
            assert!(seat.get("turn").is_none());
            // Neither half admits anything.
            assert!(get(&c, "task.demo.12").await.get("last").is_none());
            let live = picture(&c).await;
            // A cold projector folds the whole index again.
            apply(&Projector::default(), &c, mend_turn(end_phase), 3).await;
            assert_eq!(picture(&c).await, live);
        }
    }
}

#[tokio::test]
async fn a_mend_that_breaks_its_reader_checks_is_refused() {
    let (_, c) = context();
    let p = Projector::default();

    let mut bare = mend_turn("started");
    bare["body"].as_object_mut().unwrap().remove("mend");
    refuse(&p, &c, bare, 1, "started without mend").await;

    let mut round_end_done = example("evt.bridge.turn.v3", "round-end-done");
    round_end_done["body"]["mend"] = json!("refused-8865-7c1e");
    refuse(&p, &c, round_end_done.clone(), 1, "round-end-done").await;

    let trigger = json!([{
        "seq": 115931,
        "delivery": 1,
        "kind": "assign",
        "from": "coordinator",
        "to": {"kind":"worker","role":"impl","repo":"demo","issue":12},
        "repo": "demo",
        "issue": 12,
        "at": "20261219T090900Z",
        "preview": "assign"
    }]);
    for phase in ["started", "ended", "failed"] {
        let base = mend_turn(phase);
        let mut v2 = base.clone();
        v2["env"]["v"] = json!(2);
        refuse(&p, &c, v2, 1, &format!("{phase} v2")).await;
        for (field, value) in [
            ("can_write", json!(true)),
            ("family", json!("claude")),
            ("runtime", json!("claude")),
            ("model", json!("claude-opus-5-5")),
            ("override", json!("req-2495-7c1e")),
            ("from_turn", json!("evt-0111-7c1e")),
            ("role", json!("reviewer")),
            (
                "note",
                json!({"seq":115931,"kind":"assign","from":"coordinator"}),
            ),
            (
                "notes",
                json!([{"id":"note-a","seq":115931,"kind":"assign","from":"coordinator"}]),
            ),
            ("trigger", trigger.clone()),
        ] {
            let mut bad = base.clone();
            bad["body"][field] = value;
            refuse(&p, &c, bad, 1, &format!("{phase} {field}")).await;
        }
        let mut reviewer = base.clone();
        reviewer["body"]["seat"]["role"] = json!("review");
        refuse(&p, &c, reviewer, 1, &format!("{phase} seat.role")).await;

        let mut topic = base.clone();
        topic["body"]["seat"] = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
        refuse(&p, &c, topic, 1, &format!("{phase} seat.kind")).await;
    }

    let mut idle_mend = mend_turn("ended");
    idle_mend["body"]["idle"] = json!({});
    refuse(&p, &c, idle_mend, 1, "ended idle").await;

    // Even after a task closure on a seat, a malformed mend start is never
    // accepted as a repeated close.
    for topic in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, close_turn(topic, "landed", "started", 1, false), 1).await;
        apply(&p, &c, close_turn(topic, "landed", "ended", 1, false), 2).await;
        let mut bad = close_turn(topic, "landed", "started", 2, true);
        bad["env"]["v"] = json!(3);
        bad["body"]["mend"] = json!("refused-8865-7c1e");
        if !topic {
            bad["body"]["runtime"] = json!("claude");
        }
        refuse(
            &p,
            &c,
            bad,
            3,
            if topic {
                "topic mend after close"
            } else {
                "worker mend with runtime after close"
            },
        )
        .await;
    }

    // A mend start followed by a non-mend end admitting a note is refused.
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, mend_turn("started"), 1).await;
    let mut bad_end = mend_turn("ended");
    bad_end["body"].as_object_mut().unwrap().remove("mend");
    bad_end["body"]["notes"] =
        json!([{"id":"note-a","seq":115931,"kind":"assign","from":"coordinator"}]);
    refuse(&p, &c, bad_end, 2, "end admits note after mend start").await;

    // An older index entry with an invalid mend is excluded on full replay:
    // it neither appears in the timeline nor clears the owed push wait.
    let (_, c) = context();
    apply_owed(&Projector::default(), &c).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "push");
    c.hub
        .doc_create(
            "doc.state.event.00000000000000000002",
            json!({"message": msg(round_end_done, 2).to_json()}),
        )
        .await
        .unwrap();
    let p = Projector::default();
    apply(&p, &c, mend_turn("started"), 3).await;
    apply(&p, &c, mend_turn("ended"), 4).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "push");
    let places: Vec<_> = get(&c, "timeline.demo.12").await["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["place"].as_u64())
        .collect();
    assert_eq!(places, vec![Some(1), Some(3), Some(4)]);
}

fn park_for(cause: &str) -> Value {
    let mut v = park();
    v["body"]["for"] = json!(cause);
    v
}

#[tokio::test]
async fn a_park_with_for_that_names_a_seat_or_binds_is_refused() {
    let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    let mut binding =
        example("evt.coordinator.decision.v2", "v3-assign-binds-a-worker")["body"]["binding"]
            .take();
    binding["worker"] = worker.clone();
    for (field, value) in [
        ("to", json!("controller")),
        ("worker", worker),
        ("binding", binding),
        ("tier", json!(2)),
        ("override", json!({"request":"ov-1"})),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut named = park_for("room");
        named["body"][field] = value;
        refuse(&p, &c, named.clone(), 1, field).await;
        // The rest of the event is good: without `for` State takes it.
        named["body"].as_object_mut().unwrap().remove("for");
        apply(&p, &c, named, 1).await;
    }
    let (_, c) = context();
    apply(&Projector::default(), &c, park_for("room"), 1).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "room");
}

fn admission(cause: &str) -> Value {
    let mut v = example("evt.coordinator.decision.v2", "paused");
    v["env"]["about"]["issue"] = json!(12);
    if cause != "paused" {
        v["body"].as_object_mut().unwrap().remove("paused");
        v["body"]["for"] = json!(cause);
        v["body"]["reason"] = json!("dispatch refused");
    }
    v
}

fn refused_at(cause: &str, trigger: u64) -> Value {
    let mut event = admission(cause);
    event["body"]["trigger"] = json!(trigger);
    event
}

fn bind_refused(trigger: u64) -> Value {
    let mut event = refused_at("room", trigger);
    let body = &mut event["body"];
    body.as_object_mut().unwrap().remove("for");
    body["state"] = json!("not-acted");
    body["rule"] = json!("queue-bind-refused");
    body["reason"] = json!("bind refused: tree in use");
    event
}

async fn assert_status_word(c: &Ctx, word: &str) {
    for opts in [&[][..], &["demo#12"]] {
        let shown = status(c, opts).await.unwrap();
        let line = shown
            .text
            .lines()
            .find(|l| l.starts_with("demo#12 "))
            .unwrap();
        assert!(line.split_whitespace().any(|s| s == word), "{line}");
    }
}

#[tokio::test]
async fn a_refused_bind_ends_admission_before_the_next_pause() {
    let (_, c) = context();
    let p = Projector::saving_every(1);
    apply(&p, &c, labelled(&["ready"]), 1).await;
    apply(&p, &c, refused_at("paused", 1), 2).await;
    assert_status_word(&c, "paused").await;
    for seq in [3, 4] {
        apply(&p, &c, bind_refused(seq - 1), seq).await;
        assert_status_word(&c, "QUEUED").await;
        let task = get(&c, "task.demo.12").await;
        assert!(task.get("waits").is_none());
        assert_eq!(task["state"]["place"], 3);
    }
    let restarted = Projector::saving_every(1);
    // A late copy of the original pause cannot restore it.
    apply(&restarted, &c, refused_at("paused", 1), 5).await;
    assert_status_word(&c, "QUEUED").await;
    let since = "20261226T070000Z";
    let pause = taken_at(refused_at("paused", 5), 6, since);
    assert_eq!(restarted.handle(&c, &pause).await, Handled::Done);
    let timeline = get(&c, "timeline.demo.12").await;
    let row = timeline["rows"].as_array().unwrap().last().unwrap();
    assert_eq!(row["place"], 6);
    assert_eq!(
        row["change"],
        json!({"from":"QUEUED","to":"WAITING","for":"hold"})
    );
    assert_eq!(row["paused"], true);
    apply(&Projector::default(), &c, bind_refused(3), 7).await;
    assert_status_word(&c, "paused").await;
    let task = get(&c, "task.demo.12").await;
    assert_eq!(task["state"]["place"], 6);
    assert_eq!(task["state"]["since"], since);
}

#[tokio::test]
async fn only_an_automatic_offer_can_retire_an_admission_wait() {
    let (_, c) = context();
    let p = Projector::saving_every(1);
    apply(&p, &c, labelled(&["ready"]), 1).await;
    apply(&p, &c, refused_at("room", 1), 2).await;
    // An operator's step or a repeated request can fail beside this wait.
    let mut other = bind_refused(2);
    other["body"]["rule"] = json!("queue-assign");
    apply(&p, &c, other, 3).await;
    assert_status_word(&c, "room").await;
    let mut question = park_for("owner");
    question["env"]["about"]["ask"] = json!("q-1234abcd");
    apply(&p, &c, question, 4).await;
    apply(&Projector::default(), &c, bind_refused(3), 5).await;
    let task = get(&c, "task.demo.12").await;
    assert_waits(&task, "owner", "dependency");
    assert_eq!(task["state"]["place"], 4);
}

#[tokio::test]
async fn admission_requires_a_trigger_from_this_time_in_the_queue() {
    let (_, c) = context();
    let p = Projector::saving_every(1);
    apply(&p, &c, labelled(&["ready"]), 1).await;
    apply(&p, &c, labelled(&[]), 2).await;
    apply(&p, &c, labelled(&["ready"]), 3).await;
    let restarted = Projector::default();
    apply(&restarted, &c, refused_at("paused", 1), 4).await;
    let task = get(&c, "task.demo.12").await;
    assert_eq!(task["state"]["name"], "QUEUED");
    assert!(task["queue"].is_object());
    apply(&restarted, &c, labelled(&["ready", "priority"]), 5).await;
    apply(&restarted, &c, refused_at("room", 3), 6).await;
    assert_waits(&get(&c, "task.demo.12").await, "room", "");
}

fn coordinator_question(trigger: u64) -> Value {
    let mut question = refused_at("owner", trigger);
    question["body"]["rule"] = json!("owner-question");
    question["body"]["reason"] = json!("waiting for q-0123abcd: no worker starts until then");
    question
}

#[tokio::test]
async fn admission_preserves_the_coordinators_owner_question_until_a_new_offer() {
    let (_, c) = context();
    let p = Projector::saving_every(1);
    apply(&p, &c, labelled(&["ready"]), 1).await;
    apply(&p, &c, refused_at("paused", 1), 2).await;
    apply(&p, &c, coordinator_question(2), 3).await;
    let restarted = Projector::default();
    apply(&restarted, &c, refused_at("room", 1), 4).await;
    apply(&restarted, &c, labelled(&["needs-owner"]), 5).await;
    let task = get(&c, "task.demo.12").await;
    assert_waits(&task, "owner", "q-0123abcd");
    assert_eq!(task["state"]["place"], 3);
    let mut answer = example("evt.owner.answer.v1", "accept");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    answer["body"]["id"] = json!("q-0123abcd");
    apply(&restarted, &c, answer, 6).await;
    apply(&restarted, &c, labelled(&["ready"]), 7).await;
    apply(&restarted, &c, refused_at("room", 7), 8).await;
    assert_waits(&get(&c, "task.demo.12").await, "room", "");
}

#[tokio::test]
async fn a_refused_automatic_bind_retires_the_older_coordinator_question() {
    let (_, c) = context();
    let p = Projector::saving_every(1);
    apply(&p, &c, labelled(&["ready"]), 1).await;
    apply(&p, &c, coordinator_question(1), 2).await;
    assert_status_word(&c, "owner").await;
    let mut answer = example("evt.owner.answer.v1", "accept");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    answer["body"]["id"] = json!("q-0123abcd");
    apply(&p, &c, answer, 3).await;
    assert_status_word(&c, "owner").await;
    apply(&p, &c, bind_refused(3), 4).await;
    assert_status_word(&c, "QUEUED").await;
    let restarted = Projector::saving_every(1);
    apply(&restarted, &c, coordinator_question(1), 5).await;
    assert_status_word(&c, "QUEUED").await;
    apply(&restarted, &c, coordinator_question(5), 6).await;
    apply(&restarted, &c, bind_refused(3), 7).await;
    assert_status_word(&c, "owner").await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["place"], 6);
}

#[tokio::test]
async fn a_delayed_bind_refusal_retires_the_question_across_ready_changes() {
    for restored in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, labelled(&["ready"]), 1).await;
        apply(&p, &c, coordinator_question(1), 2).await;
        let mut answer = example("evt.owner.answer.v1", "accept");
        answer["env"]["about"] = json!({"repo":"demo","issue":12});
        answer["body"]["id"] = json!("q-0123abcd");
        apply(&p, &c, answer, 3).await;
        apply(&p, &c, labelled(&[]), 4).await;
        if restored {
            apply(&p, &c, labelled(&["ready"]), 5).await;
        }
        assert_waits(&get(&c, "task.demo.12").await, "owner", "q-0123abcd");
        apply(&p, &c, bind_refused(3), 6).await;
        assert!(get(&c, "task.demo.12").await.get("waits").is_none());
        if !restored {
            apply(&p, &c, labelled(&["ready"]), 7).await;
        }
        assert_status_word(&c, "QUEUED").await;
    }
}

#[tokio::test]
async fn an_automatic_park_records_admission_beside_a_named_block() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(&["ready"]), 1).await;
    apply(&p, &c, coordinator_question(1), 2).await;
    let mut answer = example("evt.owner.answer.v1", "accept");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    answer["body"]["id"] = json!("q-0123abcd");
    apply(&p, &c, answer.clone(), 3).await;
    let mut block = park_for("owner");
    block["env"]["about"]["ask"] = json!("q-1234abcd");
    apply(&p, &c, block, 4).await;
    apply(&p, &c, refused_at("room", 3), 5).await;
    assert_waits(&get(&c, "task.demo.12").await, "owner", "dependency");
    answer["body"]["id"] = json!("q-1234abcd");
    apply(&p, &c, answer, 6).await;
    assert_status_word(&c, "room").await;
}

#[tokio::test]
async fn a_refused_automatic_bind_keeps_independent_blocks() {
    for ask in [None, Some("q-1234abcd")] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, labelled(&["ready"]), 1).await;
        let mut block = park_for("owner");
        if let Some(ask) = ask {
            block["env"]["about"]["ask"] = json!(ask);
        }
        apply(&p, &c, block, 2).await;
        apply(&p, &c, coordinator_question(2), 3).await;
        apply(&p, &c, bind_refused(3), 4).await;
        assert_waits(&get(&c, "task.demo.12").await, "owner", "dependency");
    }
}

#[tokio::test]
async fn status_and_timeline_distinguish_pause_hold_room_and_owner() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(&["ready"]), 1).await;
    for (seq, cause) in [
        (2, "hold"),
        (3, "paused"),
        (4, "hold"),
        (5, "room"),
        (6, "owner"),
    ] {
        let event = if cause == "owner" {
            park_for(cause)
        } else {
            admission(cause)
        };
        apply(&p, &c, event, seq).await;
        let task = get(&c, "task.demo.12").await;
        let timeline = get(&c, "timeline.demo.12").await;
        let row = timeline["rows"].as_array().unwrap().last().unwrap();
        let paused = cause == "paused";
        let on = if paused { "hold" } else { cause };
        assert_waits(&task, on, "");
        assert_eq!(task["state"]["place"], seq);
        assert_eq!(
            task["state"].get("paused"),
            paused.then_some(&Value::Bool(true))
        );
        assert_eq!(row.get("paused"), task["state"].get("paused"));
        assert_eq!(row["change"]["for"], on);
        assert_status_word(&c, cause).await;
    }
}

#[tokio::test]
async fn losing_ready_retires_only_admission_waits_even_after_restart() {
    for cause in ["room", "paused", "owner", "allowance"] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, labelled(&["ready"]), 1).await;
        apply(&p, &c, admission(cause), 2).await;
        let restarted = Projector::default();
        apply(&restarted, &c, labelled(&["blocked"]), 3).await;
        for seq in 3..=5 {
            if seq == 4 {
                apply(&restarted, &c, admission(cause), seq).await;
            } else if seq == 5 {
                apply(&restarted, &c, labelled(&["ready"]), seq).await;
            }
            let t = get(&c, "task.demo.12").await;
            assert_eq!(t["state"]["name"], "QUEUED", "{t}");
            assert!(t.get("waits").is_none());
            assert_eq!(t.get("queue").is_some(), seq == 5);
        }
    }
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(&["ready"]), 1).await;
    let mut question = park_for("owner");
    question["env"]["about"]["ask"] = json!("q-1234abcd");
    apply(&p, &c, question, 2).await;
    apply(&p, &c, refused_at("paused", 1), 3).await;
    assert_status_word(&c, "paused").await;
    apply(&Projector::default(), &c, labelled(&["needs-owner"]), 4).await;
    let task = get(&c, "task.demo.12").await;
    assert_waits(&task, "owner", "dependency");
    // Dropping admission reveals the named wait again at this transition.
    assert_eq!(task["state"]["place"], 4);
    assert!(task.get("queue").is_none());
}

// hgl-ai#3880: a task that waits for a free place asks the owner nothing.
#[tokio::test]
async fn a_park_waits_for_the_cause_that_it_states() {
    for (cause, shown) in [
        (None, "owner"),
        (Some("owner"), "owner"),
        (Some("room"), "room"),
        (Some("allowance"), "allowance"),
        (Some("family"), "family"),
        // There is no Ready, so there is no review to wait for.
        (Some("review"), "owner"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, cause.map_or_else(park, park_for), 1).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["state"]["name"], "WAITING");
        assert_eq!(task["state"]["for"], shown);
        assert_eq!(task["state"]["detail"], "waiting for a dependency");
        assert_eq!(task["waits"]["on"], shown);
        let rows = get(&c, "timeline.demo.12").await["rows"].clone();
        assert_eq!(rows[0]["change"]["for"], shown);
        // What ends the wait does not depend on its cause.
        let mut unblock = park();
        unblock["body"]["action"] = json!("unblock");
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, unblock.clone(), 2).await;
            assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "QUEUED");
        }
    }
}

#[tokio::test]
async fn a_park_for_a_review_outlives_a_change_of_the_pull_request() {
    for (cause, queued) in [("review", false), ("review", true), ("signoff", true)] {
        let (_, c) = context();
        let p = Projector::saving_every(1);
        if cause == "review" {
            apply(&p, &c, readied("demo", 12), 1).await;
        }
        let (opened_at, park) = if queued {
            let trigger = 2;
            apply(&p, &c, labelled(&["ready"]), trigger).await;
            (trigger + 1, refused_at(cause, trigger))
        } else {
            (2, park_for(cause))
        };
        let mut opened = forge_pr_at("opened", &"a".repeat(40));
        opened["env"]["about"]["issue"] = json!(12);
        apply(&p, &c, opened, opened_at).await;
        let parked_at = opened_at + 1;
        apply(&p, &c, park, parked_at).await;
        let after = if queued { Projector::default() } else { p };
        let push = forge_pr_at("synchronized", &"b".repeat(40));
        apply(&after, &c, push, parked_at + 1).await;
        let task = get(&c, "task.demo.12").await;
        assert_eq!(task["pr"]["head"], "b".repeat(40));
        assert_waits(&task, cause, "");
        // The push ends the wait of the Ready itself, and the park goes on with it.
        let since = if cause == "review" { 1 } else { parked_at };
        assert_eq!(task["state"]["place"], since);
    }
}

#[tokio::test]
async fn a_blocked_turn_waits_for_the_owner_despite_a_park_for_room() {
    let (_, c) = context();
    let p = Projector::default();
    let [taken, start, mut end] = worker_turn("assign", "coordinator");
    end["body"]["outcome"] = json!("blocked");
    apply(&p, &c, taken, 1).await;
    apply(&p, &c, start, 2).await;
    apply(&p, &c, park_for("room"), 3).await;
    apply(&p, &c, end, 4).await;
    assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "owner");
}

/// A seat of `host-a` that reports in, as after an exchange of the bridge.
fn reports_in(state: &str) -> Value {
    let mut v = example("evt.bridge.seat.v1", state);
    v["body"]["host"] = json!("host-a");
    v
}

/// A review request that no Ready came before, or that an older one asked for.
fn review_asked() -> Value {
    let mut v = decision("review", 115924);
    v["body"]["to"] = json!("seat-r");
    v
}

/// The task after each event.
async fn tasks_after(events: &[Value]) -> Vec<Value> {
    let steps = replay_steps(events).await;
    let task = |step: &BTreeMap<String, Value>| {
        let task = step.get("doc.state.task.demo.12");
        task.cloned().unwrap_or_default()
    };
    steps.iter().map(task).collect()
}

async fn last_state(events: &[Value]) -> Value {
    tasks_after(events).await.pop().unwrap()["state"].take()
}

fn reopened() -> [Value; 2] {
    ["closed", "opened-with-text"].map(|name| {
        let mut v = labelled(&[]);
        v["body"] = example("evt.forge.issue.v1", name)["body"].take();
        v["body"]["number"] = json!(12);
        v
    })
}

#[tokio::test]
async fn a_seat_that_reports_in_after_a_blocked_turn_leaves_the_tasks_wait() {
    let ready = || readied("demo", 12);
    for before in [
        vec![],
        vec![review_asked()],
        vec![ready()],
        vec![ready(), review_asked()],
    ] {
        for noted in [true, false] {
            let [taken, start, mut end] = worker_turn("assign", "coordinator");
            end["body"]["outcome"] = json!("blocked");
            let mut events = before.clone();
            events.extend([taken, start]);
            if noted {
                events.push(example("evt.roles.blocked.v1", "blocked"));
            }
            events.extend([end, reports_in("held"), reports_in("idle")]);
            let tasks = tasks_after(&events).await;
            let [.., ended, held, idle] = tasks.as_slice() else {
                panic!("{tasks:?}")
            };
            assert_eq!(ended["state"]["for"], "owner", "{ended}");
            // `state` has the place and the time at which the wait began.
            for later in [held, idle] {
                for field in ["state", "waits", "open_waits"] {
                    assert_eq!(later[field], ended[field], "{field}");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_held_reviewer_is_waited_for_only_after_a_ready() {
    let of_reviewer = |mut v: Value| {
        v["body"]["seat"]["role"] = json!("review");
        v["body"]["role"] = json!("reviewer");
        v["body"]["host"] = json!("host-a");
        v
    };
    let mut binding = of_reviewer(bound("review", "reviewer"));
    binding["body"]["binding"]["host"] = json!("host-a");
    for ready in [false, true] {
        let [taken, start, mut end] = worker_turn("assign", "coordinator");
        end["body"]["outcome"] = json!("blocked");
        let mut events = vec![taken, start, end];
        if ready {
            events.push(readied("demo", 12));
        }
        events.push(binding.clone());
        events.extend(["held", "idle"].map(|state| of_reviewer(reports_in(state))));
        let tasks = tasks_after(&events).await;
        let [.., before, held, idle] = tasks.as_slice() else {
            panic!("{tasks:?}")
        };
        if ready {
            let seen = [before, held, idle].map(|task| task["state"]["for"].clone());
            assert_eq!(seen, ["review", "hold", "review"]);
            continue;
        }
        assert_eq!(before["state"]["for"], "owner", "{before}");
        for later in [held, idle] {
            for field in ["state", "waits", "open_waits"] {
                assert_eq!(later[field], before[field], "{field}");
            }
        }
    }
}

#[tokio::test]
async fn a_held_seat_is_waited_for_once_a_note_waits_for_it() {
    let [taken, start, end] = worker_turn("assign", "coordinator");
    let mut next = taken.clone();
    next["body"]["note"] = json!("note-0009-7c1e");
    let events = [taken, start, end, reports_in("held"), next];
    let tasks = tasks_after(&events).await;
    assert_eq!(tasks[3]["state"], tasks[2]["state"]);
    assert_waits(&tasks[4], "hold", "");
}

#[tokio::test]
async fn a_task_waits_for_a_review_only_after_a_ready_that_no_block_followed() {
    let blocked = || example("evt.roles.blocked.v1", "blocked");
    let ready = || readied("demo", 12);
    let binding = || bound("review", "reviewer");
    let [closed, opened] = reopened();
    for (events, shown) in [
        (vec![review_asked()], json!(null)),
        (vec![review_asked(), ready()], json!("review")),
        (vec![ready(), blocked()], json!("owner")),
        (vec![blocked(), ready()], json!("review")),
        // A park is no turn's end: the review goes on.
        (vec![ready(), park()], json!("review")),
        // A review with no Ready does not end the block either.
        (vec![blocked(), binding()], json!("owner")),
        (vec![blocked(), review_asked()], json!("owner")),
        // A Ready of the earlier work, also one that came while it was over.
        (
            vec![ready(), closed.clone(), opened.clone(), binding()],
            json!(null),
        ),
        (
            vec![closed.clone(), ready(), opened.clone(), binding()],
            json!(null),
        ),
        (vec![closed, opened, ready(), binding()], json!("review")),
    ] {
        let state = last_state(&events).await;
        assert_eq!(state["for"], shown, "{state}");
    }
}

#[tokio::test]
async fn a_ready_that_the_forge_confirms_late_keeps_the_note_of_a_newer_block() {
    let b = "b".repeat(40);
    let blocked = example("evt.roles.blocked.v1", "blocked");
    for (first, second, on) in [
        (ready_for(12, &b), blocked.clone(), "owner"),
        (blocked, ready_for(12, &b), "review"),
    ] {
        let mut events = vec![forge_pr_at("opened", &"a".repeat(40))];
        events.extend([first, second, labelled(&["blocked"])]);
        events.push(forge_pr_at("synchronized", &b));
        let detail = if on == "owner" { "demo#41" } else { "" };
        assert_waits(&json!({"state":last_state(&events).await}), on, detail);
    }
}

#[tokio::test]
async fn a_task_labelled_blocked_says_what_its_last_blocked_note_said() {
    let said = "Blocked: demo#12 waits on demo#41";
    let blocked = || example("evt.roles.blocked.v1", "blocked");
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(1);
    let mut unblock = park();
    unblock["body"]["action"] = json!("unblock");
    let label = || labelled(&["blocked"]);
    for (events, detail) in [
        (vec![blocked()], "blocked"),
        (vec![blocked(), label()], said),
        (vec![blocked(), escalate, label()], said),
        // The label stands when the wait has ended.
        (vec![blocked(), label(), unblock], said),
        // A later park has a cause of its own.
        (vec![blocked(), label(), park()], "waiting for a dependency"),
    ] {
        let last = last_state(&events).await;
        assert_waits(&json!({"state":last}), "owner", detail);
        assert_eq!(last["detail"] == "blocked", detail == "blocked");
    }
    let ended = last_state(&[blocked(), readied("demo", 12), label()]).await;
    assert_eq!(ended["for"], "review");
}

/// hgl-ai#7586: the label, `for` and the detail are the same for both.
#[tokio::test]
async fn a_wait_for_the_owner_says_whether_it_is_a_report_or_a_decision() {
    let said = "Blocked: demo#12 waits on demo#41";
    let blocked = || {
        let mut v = example("evt.roles.blocked.v1", "blocked");
        v["body"]["text"] = json!(said);
        v
    };
    let decide = |action: &str, trigger: u64, to: Value| {
        let mut v = park();
        v["body"]["action"] = json!(action);
        v["body"]["reason"] = json!(said);
        v["body"]["trigger"] = json!(trigger);
        v["body"]["to"] = to;
        v
    };
    let label = || labelled(&["blocked"]);
    let to_controller = || decide("escalate", 2, json!("controller"));
    let to_owner = || decide("escalate", 2, json!(null));
    let parked = || decide("park", 1, json!(null));
    // The origin after each event from the third on.
    for (then, origins) in [
        (vec![parked(), blocked()], vec!["decision", "report"]),
        (
            vec![to_controller(), to_owner()],
            vec!["report", "decision"],
        ),
        (vec![to_owner(), blocked()], vec!["decision", "report"]),
        // An escalation of something else is no word on the report.
        (
            vec![decide("escalate", 1, json!("controller"))],
            vec!["decision"],
        ),
        // The label outlasts the decision, and then stands for the note alone.
        (
            vec![to_owner(), decide("unblock", 0, json!(null))],
            vec!["decision", "report"],
        ),
    ] {
        let mut events = vec![label(), blocked()];
        events.extend(then);
        let steps = replay_steps(&events).await;
        let task = |step: usize| &steps[step]["doc.state.task.demo.12"];
        let first = &task(1)["state"];
        assert_eq!(first["origin"], "report", "{first}");
        assert_waits(task(1), "owner", said);
        for (step, origin) in (2..).zip(origins) {
            let mut expected = first.clone();
            expected["origin"] = json!(origin);
            assert_eq!(task(step)["state"], expected);
            // The event has its row, and the same wait goes on.
            let timeline = &steps[step]["doc.state.timeline.demo.12"];
            let row = timeline["rows"].as_array().unwrap().last().unwrap();
            assert_eq!(row["place"], step + 1, "{row}");
            assert!(row.get("change").is_none(), "{row}");
        }
    }
    // Before the label, and without any report.
    assert_eq!(last_state(&[blocked()]).await["origin"], "report");
    assert_eq!(last_state(&[parked()]).await["origin"], "decision");
    // No other wait has one.
    for next in [park_for("room"), readied("demo", 12)] {
        let state = last_state(&[label(), blocked(), next]).await;
        assert_ne!(state["for"], "owner", "{state}");
        assert!(state.get("origin").is_none(), "{state}");
    }
}

/// An escalation can name an earlier block than the newest.
#[tokio::test]
async fn an_escalation_of_an_earlier_block_is_still_a_report() {
    let blocked = || example("evt.roles.blocked.v1", "blocked");
    let mut unblock = park();
    unblock["body"]["action"] = json!("unblock");
    let escalate = |to: Value| {
        let mut v = park();
        v["body"]["action"] = json!("escalate");
        v["body"]["trigger"] = json!(1);
        v["body"]["to"] = to;
        v
    };
    // The end of a blocked turn that had no report of its own.
    let [_, _, mut end] = worker_turn("assign", "coordinator");
    end["body"]["outcome"] = json!("blocked");
    for first in [blocked(), end] {
        for between in [
            vec![blocked()],
            vec![blocked(), park()],
            vec![blocked(), unblock.clone()],
        ] {
            let waits = between.len() == 1 && first["env"]["kind"] == "evt.roles.blocked";
            for (to, origin) in [
                (json!("controller"), "report"),
                // The later block still stands, so this changes nothing.
                (json!(null), if waits { "report" } else { "decision" }),
            ] {
                let mut events = vec![first.clone()];
                events.extend(between.clone());
                events.push(escalate(to));
                let state = last_state(&events).await;
                assert_eq!(state["for"], "owner", "{state}");
                assert_eq!(state["origin"], origin, "{state}");
            }
        }
    }
}

/// A worker's block that waits for `waits_for`.
fn blocked_on(waits_for: Value) -> Value {
    let mut v = example("evt.roles.blocked.v1", "waits-for");
    v["body"]["waits_for"] = waits_for;
    v
}

#[tokio::test]
async fn a_worker_that_waits_for_an_issue_does_not_wait_for_the_owner() {
    let issue = json!({"issue":{"repo":"demo","issue":41}});
    let second = json!({"issue":{"repo":"other","issue":7}});
    let thread = json!({"thread":"q-0a1b2c3d"});
    let operator = json!({"operator":"Sign the build account in on host-b."});
    let later = json!({"later-kind":{"any":1}});
    let mut asked = blocked_on(json!([issue]));
    asked["env"]["about"]["ask"] = json!("q-0123abcd");
    let mut asked_later = blocked_on(json!([issue, later]));
    asked_later["env"]["about"]["ask"] = json!("q-0123abcd");
    let mut control = blocked_on(json!([issue]));
    let env = control["env"].as_object_mut().unwrap();
    env.remove("seat_parts");
    env.insert("seat".into(), json!("controller"));
    let mut topic = blocked_on(json!([issue]));
    topic["env"]["seat_parts"] = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    let mut two_kinds = issue.clone();
    two_kinds["thread"] = thread["thread"].clone();
    let mut refused = example("evt.roles.blocked.v1", "commit-refused");
    refused["body"]["waits_for"] = json!([issue]);
    for (event, on, detail) in [
        (blocked_on(json!([issue])), "change", "demo#41"),
        (
            blocked_on(json!([issue, second])),
            "change",
            "demo#41, other#7",
        ),
        (
            blocked_on(json!([issue, later])),
            "change",
            "demo#41, other",
        ),
        // The owner has something to do.
        (asked, "owner", "blocked"),
        (blocked_on(json!([issue, thread])), "owner", "blocked"),
        (blocked_on(json!([operator, issue])), "owner", "blocked"),
        // A kind that State does not know is shown, whoever is waited for.
        (blocked_on(json!([later])), "owner", "other"),
        (
            blocked_on(json!([thread, later])),
            "owner",
            "q-0a1b2c3d, other",
        ),
        (
            blocked_on(json!([issue, operator, later])),
            "owner",
            "demo#41, operator, other",
        ),
        (asked_later, "owner", "q-0123abcd, demo#41, other"),
        // The list does not count.
        (control, "owner", "blocked"),
        (topic, "owner", "blocked"),
        (blocked_on(json!([])), "owner", "blocked"),
        (blocked_on(json!([two_kinds])), "owner", "blocked"),
        (blocked_on(json!(vec![issue; 9])), "owner", "blocked"),
        (
            example("evt.roles.blocked.v1", "blocked"),
            "owner",
            "blocked",
        ),
    ] {
        let state = last_state(&[event]).await;
        assert_eq!(state["name"], "WAITING", "{state}");
        assert_eq!(state["for"], on, "{state}");
        assert_eq!(state["detail"], detail, "{state}");
    }
    let state = last_state(&[refused]).await;
    assert_waits(&json!({"state":state}), "change", "commit refused");
}

#[tokio::test]
async fn a_wait_for_many_issues_names_whole_ones_and_counts_the_rest() {
    let issue = |repo: &str, n: u64| json!({"issue":{"repo":repo,"issue":n}});
    let (a, b) = ("a".repeat(100), "b".repeat(100));
    let (c, d) = ("c".repeat(96), "d".repeat(97));
    let (e, f) = ("e".repeat(90), "f".repeat(90));
    let later = json!({"later-kind":{"any":1}});
    for (list, detail) in [
        (
            json!([issue(&a, 41), issue(&b, 7)]),
            format!("{b}#7, and 1 more"),
        ),
        // A short name keeps its place beside long ones.
        (
            json!([issue(&a, 41), issue(&b, 42), issue("demo", 43), later]),
            format!("{a}#41, demo#43, other, and 1 more"),
        ),
        (
            json!(vec![issue(&a, 1234567); 8]),
            format!("{a}#1234567, and 7 more"),
        ),
        // Just 200 bytes, with a count and without.
        (
            json!([issue(&a, 41), issue(&e, 42), issue(&f, 43)]),
            format!("{e}#42, {f}#43, and 1 more"),
        ),
        (
            json!([issue(&c, 41), issue(&d, 7)]),
            format!("{c}#41, {d}#7"),
        ),
    ] {
        let state = last_state(&[blocked_on(list)]).await;
        assert_eq!(state["for"], "change", "{state}");
        assert_eq!(state["detail"], detail, "{state}");
        assert!(detail.len() <= 200);
    }
}

#[tokio::test]
async fn a_question_that_ends_leaves_what_else_the_block_waits_for() {
    let ask = "q-0123abcd";
    let issue = json!({"issue":{"repo":"demo","issue":41}});
    let later = json!({"later-kind":{"any":1}});
    let thread = json!({"thread":ask});
    let second = json!({"thread":"q-1234abcd"});
    let operator = json!({"operator":"Sign the build account in on host-b."});
    let asked = |list: Value| {
        let mut v = blocked_on(list);
        v["env"]["about"]["ask"] = json!(ask);
        v
    };
    let answer = answer_about(Some(12));
    // Another task asked it, or the event names none.
    let [elsewhere, nowhere] = [answer_about(Some(99)), answer_about(None)];
    let close = owner_override("close", ask, "done");
    // The asker withdrew it. The coordinator says so of a task whose `waits_for` names
    // the question: of another at any time, and of this one only after such a block.
    let [withdrawn, withdrawn_elsewhere] = [thread_over(ask, 12), thread_over(ask, 99)];
    let ends = [&answer, &elsewhere, &nowhere, &close, &withdrawn_elsewhere];
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(1);
    let label = || labelled(&["blocked"]);
    for (said, left) in [
        (asked(json!([later])), Some(("owner", "other"))),
        (
            asked(json!([issue, later])),
            Some(("change", "demo#41, other")),
        ),
        (asked(json!([issue])), Some(("change", "demo#41"))),
        // Also where the list names it, or both do.
        (
            blocked_on(json!([thread, issue])),
            Some(("change", "demo#41")),
        ),
        (asked(json!([thread, later])), Some(("owner", "other"))),
        (
            asked(json!([second, later])),
            Some(("owner", "q-1234abcd, other")),
        ),
        (asked(json!([thread])), None),
        (blocked_on(json!([thread])), None),
    ] {
        let listed = said["body"]["waits_for"].as_array().unwrap();
        let own = listed.contains(&thread).then_some(&withdrawn);
        for end in ends.into_iter().chain(own) {
            let mut orders = vec![
                vec![said.clone(), end.clone()],
                vec![said.clone(), escalate.clone(), end.clone()],
                vec![said.clone(), label(), end.clone()],
                vec![said.clone(), escalate.clone(), label(), end.clone()],
            ];
            let late = [said.clone(), end.clone(), escalate.clone()];
            // An escalation stands for the question of the envelope alone. Without
            // one, a late escalation is about what is left.
            if left.is_some() && said["env"]["about"]["ask"].is_null() {
                let state = last_state(&late).await;
                assert_eq!(state["for"], "owner", "{state}");
                assert_eq!(state["detail"], "waiting for a dependency", "{state}");
            } else {
                orders.push([&late[..], &[label()]].concat());
                orders.push(late.into());
            }
            for events in orders {
                let state = last_state(&events).await;
                if let Some((on, detail)) = left {
                    assert_eq!(state["for"], on, "{state}");
                    assert_eq!(state["detail"], detail, "{state}");
                } else {
                    assert_eq!(state["name"], "QUEUED", "{state}");
                }
            }
        }
    }
    // What is left for the operator alone is a plain report again.
    let state = last_state(&[asked(json!([operator, issue])), answer.clone()]).await;
    assert_eq!(state["for"], "owner", "{state}");
    assert_eq!(state["detail"], "blocked", "{state}");
    // The question was over before the report came.
    let mut escalate_late = escalate.clone();
    escalate_late["body"]["trigger"] = json!(3);
    for end in ends {
        for said in [
            asked(json!([issue, later])),
            blocked_on(json!([thread, issue, later])),
        ] {
            let state = last_state(&[label(), end.clone(), said]).await;
            assert_eq!(state["for"], "change", "{state}");
            assert_eq!(state["detail"], "demo#41, other", "{state}");
        }
        for said in [blocked_on(json!([thread])), asked(json!([thread]))] {
            let events = [label(), end.clone(), said, escalate_late.clone()];
            for state in [
                last_state(&events[1..3]).await,
                last_state(&events[..3]).await,
                last_state(&events).await,
            ] {
                assert_eq!(state["name"], "QUEUED", "{state}");
            }
        }
    }
    // The end of the turn that said it brings the question back no more.
    let [taken, start, mut end] = worker_turn("assign", "coordinator");
    end["body"]["outcome"] = json!("blocked");
    end["env"]["about"]["ask"] = json!(ask);
    for said in [asked(json!([issue])), blocked_on(json!([thread, issue]))] {
        let events = [&taken, &start, &said, &answer, &end].map(Value::clone);
        let state = last_state(&events).await;
        assert_eq!(state["for"], "change", "{state}");
        assert_eq!(state["detail"], "demo#41", "{state}");
    }
}

/// The owner unit can refuse a withdrawal, so the asker's own ends no wait.
#[tokio::test]
async fn a_withdrawn_question_ends_a_wait_only_once_the_owner_unit_has_it_so() {
    let ask = "q-0123abcd";
    let issue = json!({"issue":{"repo":"demo","issue":41}});
    let said = blocked_on(json!([{"thread":ask}, issue]));
    let mut withdraw = example("evt.roles.question.v1", "withdraw");
    withdraw["env"]["about"] = json!({"repo":"demo","issue":99,"ask":ask});
    let mut other_rule = thread_over(ask, 12);
    other_rule["body"]["rule"] = json!("wait-over");
    for event in [
        withdraw.clone(),
        thread_over("q-1234abcd", 99),
        thread_over("q-0123abcde", 12),
        other_rule,
    ] {
        let state = last_state(&[said.clone(), event]).await;
        assert_eq!(state["for"], "owner", "{state}");
    }
    // An ID that the coordinator does not make.
    let (event, task) = ("0123456789abcdef", "000000000000000c");
    for rest in [
        String::new(),
        "-".into(),
        format!("-{event}"),
        format!("-{event}-"),
        format!("-{event}-{}", &task[1..]),
        format!("-{}-{task}", &event[1..]),
        format!("-{event}-{task}0"),
        format!("-{event}-{task}-0"),
        format!("-{}-{task}", event.to_uppercase()),
    ] {
        let mut over = thread_over(ask, 12);
        over["env"]["id"] = json!(format!("wait-thread-over-{ask}{rest}"));
        let state = last_state(&[said.clone(), over]).await;
        assert_eq!(state["for"], "owner", "{rest}: {state}");
    }
    // A conversation that is over can be opened again.
    let talk = "c-0123abcd";
    let talks = blocked_on(json!([{"thread":talk}, issue]));
    for events in [
        [talks.clone(), thread_over(talk, 12)],
        [thread_over(talk, 99), talks],
    ] {
        let state = last_state(&events).await;
        assert_eq!(state["for"], "owner", "{state}");
    }
    let state = last_state(&[said, withdraw, thread_over(ask, 12)]).await;
    assert_eq!(state["for"], "change", "{state}");
    assert_eq!(state["detail"], "demo#41", "{state}");
}

#[tokio::test]
async fn each_report_keeps_its_own_wait_and_escalation() {
    let (ask, over) = ("q-0123abcd", "q-1234abcd");
    let thread = |id: &str| json!({"thread":id});
    let issue = json!({"issue":{"repo":"demo","issue":41}});
    let mut first = blocked_on(json!([thread(ask)]));
    first["body"]["text"] = json!("Blocked: the first question.");
    let mut mixed = blocked_on(json!([thread(ask), issue]));
    mixed["body"]["text"] = json!("Blocked: the first question.");
    let late = blocked_on(json!([thread(over)]));
    let mut late_asked = late.clone();
    late_asked["env"]["about"]["ask"] = json!(over);
    let mut answer = example("evt.owner.answer.v1", "accept");
    answer["env"]["about"] = json!({"repo":"demo","issue":12});
    let close = |id: &str| owner_override("close", id, "done");
    let escalate = |place: u64| {
        let mut v = park();
        v["body"]["action"] = json!("escalate");
        v["body"]["rule"] = json!("worker-blocked");
        v["body"]["trigger"] = json!(place);
        v
    };
    let label = || labelled(&["blocked"]);
    // A report with nothing left leaves the wait of the one before it.
    for late in [late, late_asked] {
        for end in [answer.clone(), close(ask)] {
            let events = [close(over), first.clone(), late.clone(), end.clone()];
            let states = tasks_after(&events).await;
            assert_waits(&states[2], "owner", "blocked");
            assert_eq!(states[3]["state"]["name"], "QUEUED", "{}", states[3]);
            let events = [
                close(over),
                mixed.clone(),
                late.clone(),
                label(),
                escalate(3),
                end,
            ];
            let states = tasks_after(&events).await;
            assert_waits(&states[3], "owner", "the first question");
            assert_eq!(states[4]["state"], states[3]["state"]);
            assert_waits(&states[5], "change", "demo#41");
        }
    }
    // A late escalation of an earlier report leaves the wait of a later one,
    // whether the earlier is over or not.
    let second = blocked_on(json!([issue]));
    for events in [
        vec![first.clone(), answer, second.clone(), escalate(1)],
        vec![first.clone(), close(ask), second.clone(), escalate(1)],
        vec![first.clone(), second.clone(), escalate(1)],
        vec![first, second.clone(), label(), escalate(1)],
    ] {
        let state = last_state(&events).await;
        assert_eq!(state["for"], "change", "{state}");
        assert_eq!(state["detail"], "demo#41", "{state}");
    }
    let state = last_state(&[mixed, second, escalate(2)]).await;
    assert_eq!(state["for"], "owner", "{state}");
    assert_eq!(state["detail"], "waiting for a dependency", "{state}");
}

#[tokio::test]
async fn an_escalated_wait_of_an_unknown_kind_keeps_the_notes_text_under_the_label() {
    let mut unknown = blocked_on(json!([{"later-kind":{"any":1}}]));
    let text = "Blocked: demo#12 waits for a release of the kit.";
    unknown["body"]["text"] = json!(text);
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(1);
    let label = || labelled(&["blocked"]);
    for (events, detail) in [
        (vec![unknown.clone(), label()], "other"),
        (vec![unknown.clone(), escalate.clone(), label()], text),
        (vec![unknown.clone(), label(), escalate.clone()], text),
        (vec![unknown, escalate], "waiting for a dependency"),
    ] {
        let state = last_state(&events).await;
        assert_eq!(state["for"], "owner", "{state}");
        assert_eq!(state["detail"], detail, "{state}");
    }
}

#[tokio::test]
async fn a_wait_for_an_issue_outlasts_its_turn_and_the_label() {
    let blocked = || blocked_on(json!([{"issue":{"repo":"demo","issue":41}}]));
    let unknown = || blocked_on(json!([{"later-kind":{"any":1}}]));
    let [taken, start, mut end] = worker_turn("assign", "coordinator");
    end["body"]["outcome"] = json!("blocked");
    // Of another worker, so the turn has no report of its own.
    let mut unmatched = blocked();
    unmatched["env"]["seat_parts"]["role"] = json!("debug");
    let mut asks = end.clone();
    asks["env"]["about"]["ask"] = json!("q-1234abcd");
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["rule"] = json!("worker-blocked");
    escalate["body"]["trigger"] = json!(1);
    let mut unblock = park();
    unblock["body"]["action"] = json!("unblock");
    let label = || labelled(&["blocked"]);
    let turn = |said: Value, end: Value| vec![taken.clone(), start.clone(), said, end];
    for (events, on, detail) in [
        (turn(blocked(), end.clone()), "change", "demo#41"),
        (turn(unmatched, end), "change", "demo#41"),
        (turn(blocked(), asks), "owner", ""),
        (vec![blocked(), label()], "change", "demo#41"),
        (vec![unknown(), label()], "owner", "other"),
        (vec![unknown(), label(), unblock.clone()], "owner", "other"),
        (
            vec![blocked(), label(), unblock.clone()],
            "change",
            "demo#41",
        ),
        (
            vec![blocked(), escalate],
            "owner",
            "waiting for a dependency",
        ),
    ] {
        let state = last_state(&events).await;
        assert_waits(&json!({"state":state}), on, detail);
        assert!(detail.is_empty() || state["detail"] == detail, "{state}");
    }
    let ended = last_state(&[blocked(), unblock]).await;
    assert_eq!(ended["name"], "QUEUED", "{ended}");
}

#[tokio::test]
async fn a_task_shows_the_headline_of_its_newest_ready_that_states_one() {
    let (_, c) = context();
    let p = Projector::default();
    let key = "task.demo.12";
    let first = example("evt.roles.ready.v1", "with-headline");
    let mut plain = first.clone();
    plain["body"].as_object_mut().unwrap().remove("headline");
    let mut newest = first.clone();
    newest["body"]["headline"] = json!("The page no longer hides a task.");
    apply(&p, &c, plain.clone(), 1).await;
    assert!(get(&c, key).await.get("headline").is_none());
    for (seq, event, shown) in [
        (2, &first, &first),
        (3, &plain, &first),
        (4, &newest, &newest),
    ] {
        for handler in [&p, &Projector::default()] {
            apply(handler, &c, event.clone(), seq).await;
            assert_eq!(get(&c, key).await["headline"], shown["body"]["headline"]);
        }
    }
}

fn labelled(names: &[&str]) -> Value {
    let mut v = example("evt.forge.issue.v1", "labelled");
    v["env"]["about"]["repo"] = json!("demo");
    v["body"]["number"] = json!(12);
    v["body"]["names"] = json!(names);
    v["body"]["labels"] = json!((1..=names.len()).collect::<Vec<_>>());
    v
}

fn usual_row<'a>(doc: &'a Value, on: &str, unit: Option<&str>) -> Option<&'a Value> {
    let mut found = doc["rows"].as_array().unwrap().iter().filter(|r| {
        r["state"] == "WAITING" && r["for"] == on && r.get("unit").and_then(Value::as_str) == unit
    });
    let row = found.next();
    assert!(found.next().is_none(), "two rows of {on} {unit:?}");
    row
}

// Each round waits for room, then for the owner. The other task of the
// repository has no unit label.
#[tokio::test]
async fn usual_times_are_the_median_of_each_step_and_unit() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let p = Projector::default();
    let names = ["ready", "unit:console", "unit:Not A Unit"];
    apply(&p, &c, labelled(&names), 1).await;
    apply(&p, &c, park_for("room"), 2).await;
    let mut seq = 2;
    for minutes in [10, 30, 20, 60] {
        clock.advance(chrono::Duration::minutes(minutes));
        apply(&p, &c, park_for("owner"), seq + 1).await;
        clock.advance(chrono::Duration::minutes(1));
        // The same wait with another reason is no new step.
        let mut again = park_for("owner");
        again["body"]["reason"] = json!("another reason");
        apply(&p, &c, again, seq + 2).await;
        clock.advance(chrono::Duration::minutes(1));
        apply(&p, &c, park_for("room"), seq + 3).await;
        seq += 3;
    }
    let mut other = park_for("room");
    other["env"]["about"]["issue"] = json!(13);
    apply(&p, &c, other.clone(), seq + 1).await;
    clock.advance(chrono::Duration::minutes(40));
    other["body"]["for"] = json!("hold");
    apply(&p, &c, other, seq + 2).await;

    let doc = get(&c, "usual.demo").await;
    assert_eq!(doc["repo"], "demo");
    assert_eq!(doc["folded"]["place"], seq + 2);
    let all = usual_row(&doc, "room", None).unwrap();
    assert_eq!(all["recent_s"], json!([600, 1800, 1200, 3600, 2400]));
    assert_eq!(all["usual_s"], 1800);
    assert_eq!(all["count"], 5);
    let unit = usual_row(&doc, "room", Some("console")).unwrap();
    assert_eq!(unit["recent_s"], json!([600, 1800, 1200, 3600]));
    assert_eq!(unit["usual_s"], 1500, "the mean of the middle two");
    let owner = usual_row(&doc, "owner", None).unwrap();
    assert_eq!(owner["recent_s"], json!([120, 120, 120, 120]));
    assert!(usual_row(&doc, "hold", None).is_none(), "it still goes on");
    let units = doc["rows"].as_array().unwrap().iter();
    assert!(
        units
            .filter_map(|r| r["unit"].as_str())
            .all(|u| u == "console")
    );

    let shown = command::run(c.hub.as_ref(), &args(&["get", "usual.demo"]))
        .await
        .unwrap();
    assert_eq!(shown.value["value"], doc);
    // A replay reads the times that the index kept, not the present time.
    let saved = c
        .hub
        .doc_get("doc.state.usual.demo")
        .await
        .unwrap()
        .unwrap();
    c.hub
        .doc_update(
            "doc.state.usual.demo",
            json!({"repo":"demo","folded":doc["folded"],"rows":[]}),
            saved.revision,
        )
        .await
        .unwrap();
    clock.advance(chrono::Duration::hours(5));
    // A delivery again restores the picture from the index.
    let mut last = park_for("hold");
    last["env"]["about"]["issue"] = json!(13);
    apply(&Projector::default(), &c, last, seq + 2).await;
    assert_eq!(get(&c, "usual.demo").await, doc);
}

#[tokio::test]
async fn usual_times_keep_the_last_fifty() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let p = Projector::default();
    apply(&p, &c, park_for("room"), 1).await;
    for n in 0..52_u64 {
        clock.advance(chrono::Duration::seconds(n as i64));
        apply(&p, &c, park_for("owner"), 2 * n + 2).await;
        apply(&p, &c, park_for("room"), 2 * n + 3).await;
    }
    let doc = get(&c, "usual.demo").await;
    let row = usual_row(&doc, "room", None).unwrap();
    assert_eq!(row["count"], 50);
    assert_eq!(row["recent_s"], json!((2..52).collect::<Vec<_>>()));
    assert_eq!(row["usual_s"], 26);
}

// State can be down while events come. It then handles them together.
#[tokio::test]
async fn a_backlog_keeps_the_times_at_which_the_hub_took_its_events() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let first = c.hub.clock().now();
    let taken = |v: Value, seq: u64, hours: i64| {
        let mut m = msg(v, seq);
        m.place = m
            .place
            .with_accepted_at(first + chrono::Duration::hours(hours));
        m
    };
    let parked = taken(park_for("room"), 1, 0);
    let asked = taken(park_for("owner"), 2, 1);
    let parked_again = taken(park_for("room"), 3, 3);
    clock.advance(chrono::Duration::hours(9));
    let p = Projector::default();
    assert_eq!(p.handle(&c, &parked).await, Handled::Done);
    assert_eq!(p.handle(&c, &asked).await, Handled::Done);
    let doc = get(&c, "usual.demo").await;
    let room = usual_row(&doc, "room", None).unwrap();
    assert_eq!(room["recent_s"], json!([3600]));
    let since = hgl_ai_kit::clock::utc_stamp(first + chrono::Duration::hours(1));
    assert_eq!(get(&c, "task.demo.12").await["state"]["since"], since);
    // An interrupted event keeps its time for the restart that finishes it.
    bus.cut("doc.state.task.demo.12", 0);
    assert!(matches!(
        p.handle(&c, &parked_again).await,
        Handled::Stuck(_)
    ));
    clock.advance(chrono::Duration::hours(9));
    let restarted = Projector::default();
    assert_eq!(restarted.handle(&c, &parked_again).await, Handled::Done);
    let doc = get(&c, "usual.demo").await;
    let owner = usual_row(&doc, "owner", None).unwrap();
    assert_eq!(owner["recent_s"], json!([7200]));
    let room = usual_row(&doc, "room", None).unwrap();
    assert_eq!(room["recent_s"], json!([3600]));
}

// hgl-ai#3672: a control seat's turn has its bridge's relay and no host file.
crate::integration_items!("tests_unit.rs");

/// An event as the hub took it at `at`, a compact stamp.
fn taken_at(v: Value, seq: u64, at: &str) -> Message {
    let mut m = msg(v, seq);
    let at = hgl_ai_kit::clock::parse_stamp(at).unwrap();
    m.place = m.place.with_accepted_at(at);
    m
}

#[tokio::test]
async fn a_day_has_a_line_of_each_kind() {
    let (_, c) = context();
    let p = Projector::default();
    let mut release = example("evt.release.published.v1", "published");
    release["env"]["about"] = json!({"repo":"demo"});
    // Issue 12 has a headline, 17 only its title, and 1007 neither.
    let mut headline = example("evt.lander.landed.v1", "review-two-stages");
    let mut title = headline.clone();
    headline["env"]["about"]["issue"] = json!(12);
    title["env"]["about"]["issue"] = json!(17);
    title["env"]["about"]["pr"] = json!(35);
    let mut secret = example("evt.rules.changed.v1", "repo-cap");
    secret["body"]["reason"] = json!("two\nlines, token=abcdefghijklmnop");
    let ready = example("evt.roles.ready.v1", "with-headline");
    let events = [
        ready.clone(),
        example("evt.forge.issue.v1", "opened-with-text"),
        release,
        headline,
        title,
        example("evt.lander.landed.v1", "by-rules"),
        example("evt.deploy.rolled.v1", "rolled"),
        example("evt.deploy.rolled_back.v1", "complete-over-marked"),
        example("evt.rules.changed.v1", "repo-cap"),
        secret,
    ];
    for (seq, v) in (1..).zip(events) {
        let m = taken_at(v, seq, &format!("20261218T0100{seq:02}Z"));
        assert_eq!(p.handle(&c, &m).await, Handled::Done, "place {seq}");
    }
    let doc = get(&c, "day.2026-12-18").await;
    assert_eq!(doc["day"], "2026-12-18");
    assert_eq!(doc["folded"], json!({"id":"event-10","place":10}));
    assert!(doc.get("cut").is_none());
    assert_eq!(
        doc["lines"],
        json!([
            {"at":"20261218T010003Z","kind":"release","text":"demo 2026.12.12",
             "repo":"demo","version":"2026.12.12"},
            {"at":"20261218T010004Z","kind":"landing","text":ready["body"]["headline"],
             "repo":"demo","issue":12,"pr":34},
            {"at":"20261218T010005Z","kind":"landing","text":"Preserve newlines",
             "repo":"demo","issue":17,"pr":35},
            {"at":"20261218T010006Z","kind":"landing","text":"hgl-ai PR #365",
             "repo":"hgl-ai","issue":1007,"pr":365},
            {"at":"20261218T010007Z","kind":"deploy","text":"bridge a1b2c3d rolled on host-a",
             "unit":"bridge","version":"a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
             "hosts":["host-a"]},
            {"at":"20261218T010008Z","kind":"deploy",
             "text":"builder 3c4d5e6 rolled back to another build of it on host-a: \
                health: hub check failed",
             "unit":"builder","version":"3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f",
             "hosts":["host-a"]},
            {"at":"20261218T010009Z","kind":"rule",
             "text":"fleet.open_prs.hgl-ai: hgl-ai may have 6 open pull requests",
             "key":"fleet.open_prs.hgl-ai","revision":45,"thread":"q-48e3329e"},
            {"at":"20261218T010010Z","kind":"rule",
             "text":"fleet.open_prs.hgl-ai: two lines, [redacted]",
             "key":"fleet.open_prs.hgl-ai","revision":45,"thread":"q-48e3329e"},
        ])
    );
    let shown = command::run(c.hub.as_ref(), &args(&["get", "day.2026-12-18"]))
        .await
        .unwrap();
    assert_eq!(shown.value["value"], doc);
}

#[tokio::test]
async fn a_unit_rolled_on_three_hosts_is_one_line_and_so_is_an_event_given_twice() {
    let (_, c) = context();
    let p = Projector::default();
    let mut seq = 0;
    for host in ["host-a", "host-b", "host-c"] {
        let mut v = example("evt.deploy.rolled.v1", "rolled");
        v["body"]["host"] = json!(host);
        seq += 1;
        for handler in [&p, &p, &Projector::default()] {
            apply(handler, &c, v.clone(), seq).await;
        }
    }
    let day = get(&c, "day.2026-12-18").await;
    let lines = day["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["hosts"], json!(["host-a", "host-b", "host-c"]));
    assert_eq!(lines[0]["text"], "bridge a1b2c3d rolled on 3 hosts");

    let mut back = example("evt.deploy.rolled_back.v1", "rolled-back");
    back["body"]["host"] = json!("host-c");
    apply(&p, &c, back, 4).await;
    let day = get(&c, "day.2026-12-18").await;
    assert_eq!(day["lines"].as_array().unwrap().len(), 1);
    assert_eq!(day["lines"][0]["hosts"], json!(["host-a", "host-b"]));
    assert_eq!(
        day["lines"][0]["text"],
        "bridge a1b2c3d rolled on 2 hosts; rolled back on host-c: health: hub check failed"
    );

    // A landing given twice, also after a restart.
    let landed = example("evt.lander.landed.v1", "by-owner");
    for handler in [&p, &p, &Projector::default()] {
        apply(handler, &c, landed.clone(), 5).await;
    }
    let day = get(&c, "day.2026-12-18").await;
    assert_eq!(day["lines"].as_array().unwrap().len(), 2);
    assert_eq!(day["lines"][1]["text"], "hgl-ai PR #2411");
    assert!(day["lines"][1].get("issue").is_none());
}

#[tokio::test]
async fn a_host_stands_on_the_line_of_the_one_version_that_it_has() {
    let (_, c) = context();
    let p = Projector::default();
    let back = example("evt.deploy.rolled_back.v1", "rolled-back");
    let newer = example("evt.deploy.rolled.v1", "rolled");
    let mut older = newer.clone();
    older["body"]["version"] = back["body"]["prior"].clone();
    let mut elsewhere = older.clone();
    elsewhere["body"]["host"] = json!("host-b");
    // Another unit on the same host is left alone.
    let other = example("evt.deploy.rolled.v1", "rolled-by-override");
    let seen = [
        (older, json!([["host-a"]])),
        (elsewhere, json!([["host-a", "host-b"]])),
        (other, json!([["host-a", "host-b"], ["host-a"]])),
        (newer.clone(), json!([["host-b"], ["host-a"], ["host-a"]])),
        (back, json!([["host-b", "host-a"], ["host-a"], []])),
        (newer, json!([["host-b"], ["host-a"], ["host-a"]])),
    ];
    let mut texts = Vec::new();
    for (seq, (v, hosts)) in (1..).zip(seen) {
        apply(&p, &c, v, seq).await;
        let day = get(&c, "day.2026-12-18").await;
        let lines = day["lines"].as_array().unwrap();
        let shown: Vec<_> = lines.iter().map(|l| l["hosts"].clone()).collect();
        assert_eq!(json!(shown), hosts, "place {seq}");
        texts = lines.iter().map(|l| l["text"].clone()).collect();
    }
    // The text keeps where each was rolled that day.
    assert_eq!(texts[0], "bridge 9f8e7d6 rolled on 2 hosts");
    assert_eq!(
        texts[2],
        "bridge a1b2c3d rolled on host-a; was rolled back on host-a: health: hub check failed"
    );
}

#[tokio::test]
async fn midnight_in_utc_by_the_time_of_the_hub_parts_two_days() {
    let (_, c) = context();
    let p = Projector::default();
    let v = example("evt.deploy.rolled.v1", "rolled");
    for (seq, at) in [(1, "20261217T235959Z"), (2, "20261218T000000Z")] {
        assert_eq!(
            p.handle(&c, &taken_at(v.clone(), seq, at)).await,
            Handled::Done
        );
    }
    for (day, seq, at) in [
        ("2026-12-17", 1, "20261217T235959Z"),
        ("2026-12-18", 2, "20261218T000000Z"),
    ] {
        let doc = get(&c, &format!("day.{day}")).await;
        assert_eq!(doc["folded"]["place"], seq);
        assert_eq!(doc["lines"].as_array().unwrap().len(), 1);
        assert_eq!(doc["lines"][0]["at"], at);
    }
}

// A restart folds the index again. A day whose events can be gone stays.
#[tokio::test]
async fn a_restart_repairs_a_recent_day_and_leaves_an_older_one() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let rolled = example("evt.deploy.rolled.v1", "rolled");
    let p = Projector::default();
    apply(&p, &c, rolled.clone(), 1).await;
    let good = get(&c, "day.2026-12-18").await;
    let mut damaged = good.clone();
    damaged["lines"] = json!([]);
    let damage = async || {
        let key = "doc.state.day.2026-12-18";
        let at = c.hub.doc_get(key).await.unwrap().unwrap().revision;
        c.hub.doc_update(key, damaged.clone(), at).await.unwrap();
    };
    damage().await;
    clock.advance(chrono::Duration::days(14));
    apply(&Projector::default(), &c, rolled.clone(), 1).await;
    assert_eq!(get(&c, "day.2026-12-18").await, good);
    damage().await;
    clock.advance(chrono::Duration::seconds(1));
    apply(&Projector::default(), &c, rolled, 1).await;
    assert_eq!(get(&c, "day.2026-12-18").await, damaged);
}

#[tokio::test]
async fn a_day_whose_only_event_is_skipped_is_withdrawn_until_it_is_given_again() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.deploy.rolled.v1", "rolled"), 1).await;
    let good = get(&c, "day.2026-12-18").await;
    let mut v = example("override-record.v1", "skip-done");
    v["body"]["item"]["id"] = json!("event-1");
    v["body"]["aside"] = json!("event-1");
    apply(&p, &c, v.clone(), 2).await;
    let day = get(&c, "day.2026-12-18").await;
    assert_eq!(day["lines"], json!([]));
    assert_eq!(day["withdrawn"], true);
    v["body"]["way"] = json!("unskip");
    v["body"]["request"] = json!("give-again");
    apply(&p, &c, v, 3).await;
    assert_eq!(get(&c, "day.2026-12-18").await, good);
}

/// The same event as the bridge states it once it publishes v3 (hgl-ai#4656).
fn in_v3(mut v: Value) -> Value {
    if v["env"]["kind"] == "evt.bridge.turn" {
        v["env"]["v"] = json!(3);
    }
    v
}

/// The picture of these events, which a replay of the last one keeps.
async fn picture_of(events: &[Value]) -> BTreeMap<String, Value> {
    let (_, c) = context();
    let p = Projector::default();
    for (event, seq) in events.iter().zip(1..) {
        apply(&p, &c, event.clone(), seq).await;
    }
    let live = picture(&c).await;
    let last = events.last().unwrap().clone();
    apply(&Projector::default(), &c, last, events.len() as u64).await;
    assert_eq!(picture(&c).await, live);
    live
}

#[tokio::test]
async fn a_v3_turn_gives_the_same_picture_as_the_same_v2_turn() {
    let dir = "bridge/evt.bridge.turn.v2.examples/ok/";
    let mut cases: Vec<Vec<Value>> = inputs::CONTRACTS
        .iter()
        .filter(|(name, _)| name.starts_with(dir) && name.ends_with(".json"))
        .map(|(_, text)| vec![serde_json::from_str(text).unwrap()])
        .collect();
    assert!(!cases.is_empty());
    for kind in ["assign", "sendback", "review"] {
        cases.push(worker_turn(kind, "coordinator").into());
    }
    cases.push(refused_turn().into());
    cases.push(vec![inbox_turn("started"), inbox_turn("ended")]);
    let cut = example("evt.bridge.turn.v2", "failed-restart");
    let done = cut_round_end_done(&cut);
    cases.push(vec![cut, alone_after_restart(), done]);
    let [start, mut end] = assign_turn_seven();
    end["body"]["idle"] = json!({});
    let report = report_seven("test", "20261219-083000-ab0001", "ended-ask");
    let assign = assign_seven("impl", "assign-more", 122);
    cases.push(vec![assign, start, report, end]);
    for events in cases {
        let v2 = picture_of(&events).await;
        assert!(!v2.is_empty());
        let v3: Vec<_> = events.iter().cloned().map(in_v3).collect();
        assert_eq!(picture_of(&v3).await, v2);
        // The bridge is rolled between a turn's start and its end.
        let mut rolled = events;
        let last = rolled.pop().unwrap();
        rolled.push(in_v3(last));
        assert_eq!(picture_of(&rolled).await, v2);
    }
}

/// A refusal is a failed end as any other: no limit and no spent allowance.
#[tokio::test]
async fn a_turn_that_the_provider_refused_is_handled_as_any_failed_end() {
    let why = "This content was flagged for possible cybersecurity risk.";
    let key = "task.demo.12";
    let failed = |kind: &str, forge_has: bool, committed: bool| {
        let mut events = worker_turn("assign", "coordinator").map(in_v3);
        let b = events[2]["body"].as_object_mut().unwrap();
        b["phase"] = json!("failed");
        b["outcome"] = json!("failed");
        b["forge_has"] = json!(forge_has);
        b.insert("ending".into(), json!({"kind":kind,"why":why}));
        if !committed {
            b.remove("end_head");
        }
        events
    };
    for (forge_has, committed, waits) in [
        (true, true, None),
        (false, true, Some(("push", "round end"))),
        (false, false, Some(("change", why))),
    ] {
        let refused = picture_of(&failed("refused", forge_has, committed)).await;
        let crashed = picture_of(&failed("crashed", forge_has, committed)).await;
        assert_eq!(refused, crashed);
        let task = &refused[&format!("doc.state.{key}")];
        assert_ne!(task["state"]["for"], "allowance");
        if let Some((on, detail)) = waits {
            assert_waits(task, on, detail);
        }
    }
    let spent = picture_of(&failed("allowance-spent", true, true)).await;
    assert_waits(&spent[&format!("doc.state.{key}")], "allowance", "");

    // After a restart, the round end that ran alone gives its reason.
    let mut alone = alone_after_restart();
    alone["body"]["phase"] = json!("failed");
    alone["body"]["outcome"] = json!("failed");
    alone["body"]["ending"] = json!({"kind":"refused","why":why});
    let cut = example("evt.bridge.turn.v2", "failed-restart");
    let shown = picture_of(&[cut, alone].map(in_v3)).await;
    assert_waits(&shown["doc.state.task.demo.17"], "change", why);

    // Only v3 has the kind.
    let (_, c) = context();
    let [.., mut old] = failed("refused", true, true);
    old["env"]["v"] = json!(2);
    refuse(&Projector::default(), &c, old, 1, "refused in v2").await;
}

#[tokio::test]
async fn a_not_run_stall_that_names_its_seat_by_parts_is_a_row_of_the_task() {
    for name in ["not-run-wait-worker-build", "not-run-wait-worker-run"] {
        let stall = example("evt.watcher.stall.v2", name);
        let mut parts_only = stall.clone();
        parts_only["env"].as_object_mut().unwrap().remove("about");
        parts_only["body"].as_object_mut().unwrap().remove("task");
        for event in [stall.clone(), parts_only] {
            let (_, c) = context();
            apply(&Projector::default(), &c, event, 1).await;
            let rows = get(&c, "timeline.hgl-ai.12").await["rows"].clone();
            assert_eq!(rows.as_array().unwrap().len(), 1, "{name}");
            assert_eq!(rows[0]["kind"], "evt.watcher.stall", "{name}");
        }

        let (_, c) = context();
        let mut both = stall.clone();
        both["body"]["seat"] = json!("impl-1");
        refuse(&Projector::default(), &c, both, 1, "seat and parts").await;
        let mut other = stall;
        other["body"]["parts"]["issue"] = json!(13);
        refuse(&Projector::default(), &c, other, 1, "parts of another task").await;
    }
}

/// The examples of version `v` of `evt.watcher.stall` in the directory `kind`, by file name.
fn stalls(v: u32, kind: &str) -> Vec<(&'static str, Value)> {
    let dir = format!("watcher/evt.watcher.stall.v{v}.examples/{kind}/");
    let stalls: Vec<_> = inputs::CONTRACTS
        .iter()
        .filter_map(|(file, text)| {
            let name = file.strip_prefix(&dir)?;
            Some((name, serde_json::from_str(text).unwrap()))
        })
        .collect();
    assert!(!stalls.is_empty(), "v{v} {kind}");
    stalls
}

async fn records_each_valid_stall(v: u32) {
    for (name, stall) in stalls(v, "ok") {
        let (_, c) = context();
        apply(&Projector::default(), &c, stall.clone(), 1).await;
        let entry = get(&c, "event.00000000000000000001").await;
        assert_eq!(entry["message"]["body"], stall["body"], "{name}");
        assert_eq!(entry["message"]["env"]["v"], v, "{name}");
        assert!(entry.get("pending").is_none(), "{name}");
    }
}

async fn refuses_each_stall(v: u32, kind: &str) {
    for (name, stall) in stalls(v, kind) {
        let (_, c) = context();
        refuse(&Projector::default(), &c, stall, 1, name).await;
        let kept = c.hub.doc_keys("doc.state.event.").await.unwrap();
        assert!(kept.is_empty(), "v{v} {name}: {kept:?}");
    }
}

#[tokio::test]
async fn each_valid_v9_stall_is_recorded_whole() {
    records_each_valid_stall(9).await;
}

#[tokio::test]
async fn each_valid_v10_stall_is_recorded_whole() {
    records_each_valid_stall(10).await;
}

#[tokio::test]
async fn each_v9_stall_that_the_schema_or_the_reader_refuses_leaves_no_record() {
    refuses_each_stall(9, "bad").await;
    refuses_each_stall(9, "reader-bad").await;
}

#[tokio::test]
async fn each_v10_stall_that_the_schema_or_the_reader_refuses_leaves_no_record() {
    refuses_each_stall(10, "bad").await;
    refuses_each_stall(10, "reader-bad").await;
}

#[tokio::test]
async fn dropped_stall_versions_v4_and_v6_are_refused() {
    let base = example("evt.watcher.stall.v2", "not-run-wait-worker-build");
    for v in [4, 6] {
        let (_, c) = context();
        let mut stall = base.clone();
        stall["env"]["v"] = json!(v);
        refuse(&Projector::default(), &c, stall, 1, &format!("v{v}")).await;
        assert!(c.hub.doc_keys("doc.state.event.").await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn wait_overdue_timeline_row_names_on_and_debtor() {
    let late = example("evt.watcher.stall.v10", "wait-overdue-late");
    let mut late_without_about = late.clone();
    late_without_about["env"]
        .as_object_mut()
        .unwrap()
        .remove("about");
    for event in [late.clone(), late_without_about] {
        let (_, c) = context();
        apply(&Projector::default(), &c, event, 1).await;
        let rows = get(&c, "timeline.demo.12").await["rows"].clone();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["kind"], "evt.watcher.stall");
        assert_eq!(
            rows[0]["summary"],
            "wait_overdue (late): landing, owed by lander@host-a"
        );
    }

    let (_, c) = context();
    let unnamed = example("evt.watcher.stall.v10", "wait-overdue-unnamed");
    apply(&Projector::default(), &c, unnamed, 1).await;
    let rows = get(&c, "timeline.demo.15").await["rows"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(
        rows[0]["summary"],
        "wait_overdue (unnamed): unnamed, owed by coordinator"
    );

    let cases = [
        (
            json!({"unit": {"name": "state"}}),
            "wait_overdue (late): landing, owed by state",
        ),
        (
            json!({"seat": {"kind": "worker", "role": "review", "repo": "demo", "issue": 12}}),
            "wait_overdue (late): landing, owed by review-demo#12",
        ),
        (
            json!({"seat": {"kind": "topic", "name": "designer", "repo": "demo", "issue": 12}}),
            "wait_overdue (late): landing, owed by designer-demo#12",
        ),
        (
            json!({"seat": {"kind": "control", "name": "architect"}}),
            "wait_overdue (late): landing, owed by architect",
        ),
        (
            json!({"owner": {}}),
            "wait_overdue (late): landing, owed by owner",
        ),
        (
            json!({"operator": {}}),
            "wait_overdue (late): landing, owed by operator",
        ),
        (
            json!({"forge": {"name": "demo"}}),
            "wait_overdue (late): landing, owed by other",
        ),
    ];
    for (owed_by, expected) in cases {
        let (_, c) = context();
        let mut event = late.clone();
        event["body"]["owed_by"] = owed_by;
        apply(&Projector::default(), &c, event, 1).await;
        let rows = get(&c, "timeline.demo.12").await["rows"].clone();
        assert_eq!(rows[0]["summary"], expected);
    }
}

#[tokio::test]
async fn wait_overdue_reader_checks_enforce_item_debtor_and_key() {
    let base = example("evt.watcher.stall.v10", "wait-overdue-late");

    let mut two_items = base.clone();
    two_items["body"]["item"]["pass"] = json!({"repo": "demo"});
    let (_, c) = context();
    refuse(&Projector::default(), &c, two_items, 1, "two item kinds").await;

    let mut empty_debtor = base.clone();
    empty_debtor["body"]["owed_by"] = json!({});
    let (_, c) = context();
    refuse(&Projector::default(), &c, empty_debtor, 1, "empty debtor").await;

    let mut two_debtors = base.clone();
    two_debtors["body"]["owed_by"]["owner"] = json!({});
    let (_, c) = context();
    refuse(&Projector::default(), &c, two_debtors, 1, "two debtors").await;

    let mut wrong_item_key = base.clone();
    wrong_item_key["body"]["key"] = json!("wait:coordinator:task.demo.99");
    let (_, c) = context();
    refuse(
        &Projector::default(),
        &c,
        wrong_item_key,
        1,
        "item key mismatch",
    )
    .await;

    let mut wrong_about = base.clone();
    wrong_about["env"]["about"]["issue"] = json!(99);
    let (_, c) = context();
    refuse(
        &Projector::default(),
        &c,
        wrong_about,
        1,
        "about and item task mismatch",
    )
    .await;

    let mut encoded = base.clone();
    encoded["env"]["about"]["repo"] = json!("my_repo.1");
    encoded["body"]["item"]["task"]["repo"] = json!("my_repo.1");
    encoded["body"]["key"] = json!("wait:coordinator:task.my_5frepo_2e1.12");
    let (_, c) = context();
    apply(&Projector::default(), &c, encoded, 1).await;

    let mut unknown_item = base;
    unknown_item["env"].as_object_mut().unwrap().remove("about");
    unknown_item["body"]["item"] = json!({"release": {"unit": "kit"}});
    unknown_item["body"]["key"] = json!("wait:coordinator:release.kit");
    let (_, c) = context();
    apply(&Projector::default(), &c, unknown_item, 1).await;
}

#[tokio::test]
async fn a_held_train_whose_next_step_takes_no_build_needs_a_figure_of_zero() {
    let (_, c) = context();
    let p = Projector::default();
    let mut held = example("evt.watcher.stall.v9", "train-held");
    held["body"]["spent"] = json!(25);
    held["body"]["figure"] = json!(24);
    held["body"]["next"] = json!(0);
    refuse(&p, &c, held.clone(), 1, "no next build").await;
    held["body"]["next"] = json!(1);
    apply(&p, &c, held, 2).await;
}

#[tokio::test]
async fn a_bucket_one_past_its_limit_is_recorded() {
    for (name, field, size) in [
        ("bucket-size-keys", "keys", 150_001_u64),
        ("bucket-size-gb", "bytes", 40_000_000_001),
    ] {
        let (_, c) = context();
        let mut stall = example("evt.watcher.stall.v9", name);
        stall["body"][field] = json!(size);
        // As many messages as keys is the least that a bucket can hold.
        stall["body"]["messages"] = stall["body"]["keys"].clone();
        apply(&Projector::default(), &c, stall, 1).await;
    }
}

#[tokio::test]
async fn streams_of_a_hub_store_that_hold_the_same_are_in_order() {
    let (_, c) = context();
    let p = Projector::default();
    let mut stall = example("evt.watcher.stall.v9", "hub-store-file-high");
    let least = stall["body"]["largest"][2]["bytes"].as_u64().unwrap();
    stall["body"]["largest"][1]["bytes"] = json!(least);
    apply(&p, &c, stall.clone(), 1).await;
    stall["body"]["largest"][2]["bytes"] = json!(least + 1);
    refuse(&p, &c, stall, 2, "one byte more after a smaller one").await;
}

#[tokio::test]
async fn the_reader_checks_of_a_v9_stall_take_the_bound_and_no_older_version() {
    let (_, c) = context();
    let p = Projector::default();
    let mut over = example("evt.watcher.stall.v9", "disk-with-trees");
    over["body"]["over_budget"][0]["build_bytes"] = json!(50_000_000_001_u64);
    apply(&p, &c, over.clone(), 1).await;
    // To v2 the trees are unknown fields, which it does not judge.
    over["body"]["over_budget"][0]["build_bytes"] = json!(50_000_000_000_u64);
    refuse(&p, &c, over.clone(), 2, "at the budget").await;
    over["env"]["v"] = json!(2);
    apply(&p, &c, over, 3).await;
}

/// The coordinator's escalation, its note as the bridge takes it, and the
/// controller's turn on it (hgl-ai#5125).
fn escalation(reason: &str) -> [Value; 4] {
    let mut escalate = park();
    escalate["body"]["action"] = json!("escalate");
    escalate["body"]["reason"] = json!(reason);
    [
        escalate,
        example("evt.bridge.note.v1", "taken-escalate-by-topic"),
        example("evt.bridge.turn.v2", "started-escalate-by-topic"),
        example("evt.bridge.turn.v2", "ended-escalate-by-topic"),
    ]
}

#[tokio::test]
async fn an_escalated_task_keeps_its_wait_and_reason_in_the_controllers_turn() {
    let reason = "no family is left to review";
    let events = escalation(reason);
    let before = picture_of(&events[..1]).await["doc.state.task.demo.12"].clone();
    assert_waits(&before, "owner", reason);
    for n in 2..=events.len() {
        let shown = picture_of(&events[..n]).await;
        let task = &shown["doc.state.task.demo.12"];
        assert_eq!(task["state"], before["state"], "{n} events");
        assert_eq!(task["waits"], before["waits"], "{n} events");
    }
    // The same turn is work on the task where it can write.
    let [escalate, taken, mut start, _] = events;
    start["body"]["can_write"] = json!(true);
    let shown = picture_of(&[escalate, taken, start]).await;
    let task = &shown["doc.state.task.demo.12"];
    assert_eq!(task["state"]["name"], "CODING");
    assert!(task.get("waits").is_none());
}

#[tokio::test]
async fn a_wait_for_a_control_seats_turn_stands_until_that_turn_ends() {
    let [_, taken, start, end] = escalation("");
    let key = "doc.state.task.demo.12";
    let before = picture_of(std::slice::from_ref(&taken)).await[key].clone();
    assert_waits(&before, "turn", "escalate");
    let during = picture_of(&[taken.clone(), start.clone()]).await[key].clone();
    assert_eq!(during["state"], before["state"]);
    assert_eq!(during["waits"], before["waits"]);
    let after = picture_of(&[taken, start, end]).await[key].clone();
    assert_eq!(after["state"]["name"], "QUEUED");
    assert!(after.get("waits").is_none());
}

#[tokio::test]
async fn the_line_of_an_escalate_block_or_park_has_its_reason() {
    for action in ["escalate", "block", "park"] {
        let (_, c) = context();
        let p = Projector::default();
        let mut short = park();
        short["body"]["action"] = json!(action);
        short["body"]["reason"] = json!("no family\nis left");
        let mut long = short.clone();
        long["body"]["reason"] = json!("no room ".repeat(60));
        apply(&p, &c, short, 1).await;
        apply(&p, &c, long, 2).await;
        let rows = get(&c, "timeline.demo.12").await["rows"].clone();
        let first = format!("applied {action}: no family\\nis left");
        assert_eq!(rows[0]["summary"], first);
        let cut = rows[1]["summary"].as_str().unwrap();
        assert!(
            cut.starts_with(&format!("applied {action}: no room no")),
            "{cut}"
        );
        assert!(cut.len() <= 200 && cut.ends_with('\u{2026}'), "{cut}");
    }
}

async fn listed(c: &Ctx, args: &[&str]) -> anyhow::Result<hgl_ai_kit::command::Done> {
    let args: Vec<_> = ["state", "list"].iter().chain(args).copied().collect();
    let args: Vec<_> = args.into_iter().map(String::from).collect();
    command::run(c.hub.as_ref(), &args).await
}
async fn store(c: &Ctx, key: &str, value: Value) {
    let key = format!("doc.state.{key}");
    c.hub.doc_create(&key, value).await.unwrap();
}

#[tokio::test]
async fn state_list_gives_the_documents_of_each_kind() {
    let (_, c) = context();
    let keys = [
        "host.host-a",
        "seat.worker.impl.demo.7",
        "unit.state",
        "task.demo.7",
        "pr.demo.8",
        "timeline.demo.7",
        "thread.demo.7",
        "usual.demo",
        "day.2026-12-22",
    ];
    for key in keys {
        store(&c, key, json!({"of":key})).await;
    }
    for key in keys {
        let kind = key.split('.').next().unwrap();
        let shown = listed(&c, &[kind]).await.unwrap();
        assert_eq!(shown.text, format!("{key}\n"));
        let rows = shown.value.as_array().unwrap();
        assert_eq!(rows.len(), 1, "{kind}");
        assert_eq!(rows[0]["key"], key);
        assert_eq!(rows[0]["value"], json!({"of":key}));
        // What is listed is what `state get` takes and gives.
        let args = ["state", "get", key].map(String::from);
        let got = command::run(c.hub.as_ref(), &args).await.unwrap();
        assert_eq!(rows[0], got.value);
    }
}

#[tokio::test]
async fn state_list_filters_by_prefix_and_can_be_empty() {
    let (_, c) = context();
    let none = listed(&c, &["task"]).await.unwrap();
    assert_eq!((none.value, none.text.as_str()), (json!([]), ""));
    for key in ["task.demo.12", "task.demo.7", "task.demo-b.1"] {
        store(&c, key, json!({})).await;
    }
    for (prefix, text) in [
        ("demo.", "task.demo.12\ntask.demo.7\n"),
        ("demo.1", "task.demo.12\n"),
        ("demo-", "task.demo-b.1\n"),
        ("other", ""),
        ("no such", ""),
    ] {
        let shown = listed(&c, &["task", "--prefix", prefix]).await.unwrap();
        assert_eq!(shown.text, text, "{prefix}");
        assert_eq!(shown.value.as_array().unwrap().len(), text.lines().count());
    }
}

#[tokio::test]
async fn state_list_leaves_out_withdrawn_documents_and_later_parts() {
    let (_, c) = context();
    for kind in ["thread.demo", "timeline.demo", "unit"] {
        store(&c, &format!("{kind}.7"), json!({"parts":2})).await;
        store(&c, &format!("{kind}.7.2"), json!({"part":2})).await;
        store(&c, &format!("{kind}.8"), json!({"withdrawn":true})).await;
        let shown = listed(&c, &[kind.split('.').next().unwrap()])
            .await
            .unwrap();
        assert_eq!(shown.text, format!("{kind}.7\n"));
        assert_eq!(shown.value[0]["value"]["parts"], 2);
    }
}

#[tokio::test]
async fn state_list_leaves_out_a_timeline_that_state_get_refuses() {
    let Expiry { c, clock, .. } = expiry().await;
    let closed = example("evt.forge.issue.v1", "closed");
    apply(&Projector::default(), &c, closed, 1).await;
    let key = "timeline.hgl-ai.2385\n";
    assert_eq!(listed(&c, &["timeline"]).await.unwrap().text, key);
    clock.advance(chrono::Duration::minutes(5));
    assert_eq!(listed(&c, &["timeline"]).await.unwrap().text, "");
    let count = listed(&c, &["timeline", "--count"]).await.unwrap();
    assert_eq!(count.text, "0\n");
    assert_eq!(
        listed(&c, &["task"]).await.unwrap().text,
        "task.hgl-ai.2385\n"
    );
}

#[tokio::test]
async fn state_list_limits_and_counts_what_it_lists() {
    let (_, c) = context();
    for (key, value) in [
        ("thread.demo.1", json!({"withdrawn":true})),
        ("thread.demo.2", json!({"parts":2})),
        ("thread.demo.2.2", json!({"part":2})),
        ("thread.demo.3", json!({})),
        ("thread.other.4", json!({})),
    ] {
        store(&c, key, value).await;
    }
    let all = ["thread.demo.2", "thread.demo.3", "thread.other.4"];
    let cases: [(&[&str], &[&str]); 6] = [
        (&["--limit", "1"], &all[..1]),
        (&["--limit", "2"], &all[..2]),
        (&["--limit", "9"], &all),
        (&["--prefix", "demo.", "--limit", "1"], &all[..1]),
        (&["--limit", "9", "--prefix", "demo."], &all[..2]),
        (&["--prefix", "other.", "--limit", "1"], &all[2..]),
    ];
    for (options, wanted) in cases {
        let args = [&["thread"][..], options].concat();
        let shown = listed(&c, &args).await.unwrap();
        assert_eq!(shown.text.lines().collect::<Vec<_>>(), wanted, "{args:?}");
        let rows = shown.value.as_array().unwrap();
        let keys: Vec<_> = rows.iter().map(|r| r["key"].as_str().unwrap()).collect();
        assert_eq!(keys, wanted, "{args:?}");
    }
    let cases: [(&[&str], &str, u64); 4] = [
        (&["--count"], "", 3),
        (&["--prefix", "demo.", "--count"], "demo.", 2),
        (&["--count", "--prefix", "other."], "other.", 1),
        (&["--count", "--prefix", "none"], "none", 0),
    ];
    for (options, prefix, count) in cases {
        let args = [&["thread"][..], options].concat();
        let shown = listed(&c, &args).await.unwrap();
        assert_eq!(shown.text, format!("{count}\n"), "{args:?}");
        let wanted = json!({"kind":"thread","prefix":prefix,"count":count});
        assert_eq!(shown.value, wanted, "{args:?}");
    }
}

#[tokio::test]
async fn state_list_masks_secrets() {
    let (_, c) = context();
    let secret = format!("ghp_{}", "a1".repeat(12));
    let title = format!("uses {secret}");
    store(&c, "thread.demo.7", json!({"rows":[{"title":title}]})).await;
    let shown = listed(&c, &["thread"]).await.unwrap();
    assert_eq!(
        shown.value[0]["value"]["rows"][0]["title"],
        "uses [redacted]"
    );
    assert!(!shown.text.contains(&secret));
}

#[tokio::test]
async fn state_list_refuses_unknown_kinds_and_malformed_flags_as_usage() {
    let (_, c) = context();
    let malformed: [&[&str]; 19] = [
        &[],
        &["event"],
        &["tasks"],
        &["--prefix", "demo"],
        &["task", "--prefix"],
        &["task", "--prefix", "--prefix"],
        &["task", "--prefix", "a", "--prefix", "b"],
        &["task", "--other", "a"],
        &["task", "demo"],
        &["task", "--limit"],
        &["task", "--limit", "0"],
        &["task", "--limit", "-1"],
        &["task", "--limit", "+1"],
        &["task", "--limit", "abc"],
        &["task", "--limit", "1", "--limit", "2"],
        &["task", "--count", "--count"],
        &["task", "--count", "1"],
        &["task", "--count", "--limit", "1"],
        &["task", "--limit", "1", "--count"],
    ];
    for args in malformed {
        let e = listed(&c, args).await.unwrap_err();
        assert!(e.is::<hgl_ai_kit::command::Usage>(), "{args:?}: {e}");
        let kinds = "host, seat, unit, task, pr, timeline, thread, usual, day";
        assert!(e.to_string().contains(kinds), "{args:?}: {e}");
    }
}

async fn status(c: &Ctx, opts: &[&str]) -> anyhow::Result<hgl_ai_kit::command::Done> {
    let args: Vec<_> = ["status"].iter().chain(opts).copied().collect();
    let args: Vec<_> = args.into_iter().map(String::from).collect();
    command::run(c.hub.as_ref(), &args).await
}

#[tokio::test]
async fn status_filters_by_wait_cause_and_caps_rows_after_priority_order() {
    use hgl_ai_kit::Hub;
    use hgl_ai_kit::command::{EXIT_USAGE, exit_code_for};
    let (bus, _) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({"queue_priority":["beta"]}))
        .await
        .unwrap();
    let at = "20261218T000000Z";
    let task = |repo: &str, issue: u64, prio: bool, queued: Option<&str>, state: Value| {
        let mut doc = json!({"repo":repo,"issue":issue,"priority":prio,"state":state});
        if let Some(q) = queued {
            doc["queue"] = json!({"priority":prio,"created_at":q});
        }
        doc
    };
    let wait = |on: &str| json!({"name":"WAITING","since":at,"place":1,"for":on});
    let coding = json!({"name":"CODING","since":at,"place":1});
    let q1 = Some("2026-12-18T00:00:01Z");
    let q2 = Some("2026-12-18T00:00:02Z");
    let rows = [
        ("task.alpha.1", task("alpha", 1, true, q1, wait("owner"))),
        ("task.beta.2", task("beta", 2, false, q2, wait("owner"))),
        ("task.alpha.3", task("alpha", 3, false, q1, wait("room"))),
        ("task.beta.4", task("beta", 4, false, None, coding)),
    ];
    for (key, doc) in rows {
        store(&c, key, doc).await;
    }
    let host = json!({"host":"host-a","updated_at":at,"memcap_gb":32,"work_root_free_gb":100});
    store(&c, "host.host-a", host).await;

    let all = status(&c, &[]).await.unwrap().value;
    assert_eq!(all["hosts"].as_array().unwrap().len(), 1);
    let cases: [(&[&str], &[&str]); 10] = [
        (&["--for", "owner"], &["alpha#1", "beta#2"]),
        (&["--for", "OWNER"], &["alpha#1", "beta#2"]),
        (&["--for", "room"], &["alpha#3"]),
        (&["--for", "review"], &[]),
        (&["--state", "CODING", "--for", "owner"], &[]),
        (&["--limit", "2"], &["alpha#1", "beta#2"]),
        (&["--limit", "1"], &["alpha#1"]),
        (
            &["--limit", "10"],
            &["alpha#1", "beta#2", "alpha#3", "beta#4"],
        ),
        (&["--for", "owner", "--limit", "1"], &["alpha#1"]),
        (
            &["--repo", "beta", "--for", "owner", "--limit", "5"],
            &["beta#2"],
        ),
    ];
    for (options, wanted) in cases {
        let shown = status(&c, options).await.unwrap();
        let names: Vec<_> = shown.value["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| format!("{}#{}", t["repo"].as_str().unwrap(), t["issue"]))
            .collect();
        assert_eq!(names, wanted, "{options:?}");
        for name in ["alpha#1", "beta#2", "alpha#3", "beta#4"] {
            let listed = shown.text.lines().any(|l| l.starts_with(name));
            assert_eq!(listed, wanted.contains(&name), "{options:?}: {name}");
        }
        for rest in ["hosts", "seats", "aside", "overrides"] {
            assert_eq!(shown.value[rest], all[rest], "{options:?}");
        }
    }
    let refused: [&[&str]; 11] = [
        &["--for"],
        &["--for", "bogus"],
        &["--for", "--limit"],
        &["--for", "owner", "--for", "room"],
        &["--limit"],
        &["--limit", "0"],
        &["--limit", "-1"],
        &["--limit", "+1"],
        &["--limit", "abc"],
        &["--limit", "--for"],
        &["--limit", "1", "--limit", "2"],
    ];
    for options in refused {
        let why = status(&c, options).await.unwrap_err();
        assert_eq!(exit_code_for(&why), EXIT_USAGE, "{options:?}: {why}");
    }
    let secret = format!("ghp_{}", "a1".repeat(12));
    let home = ["/", "home", "/alice/creds"].concat();
    for flag in ["--for", "--limit"] {
        for sensitive in [secret.as_str(), home.as_str()] {
            let why = status(&c, &[flag, sensitive]).await.unwrap_err();
            let msg = why.to_string();
            assert_eq!(exit_code_for(&why), EXIT_USAGE, "{flag}: {msg}");
            assert!(!msg.contains(sensitive), "{flag}: {msg}");
            assert!(msg.contains("[redacted]"), "{flag}: {msg}");
        }
    }
}

#[tokio::test]
async fn status_day_reads_today_and_named_dates_masks_secrets_and_rejects_bad_input() {
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_USAGE, exit_code_for};
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let missing = status(&c, &["day"]).await.unwrap_err();
    assert_eq!(exit_code_for(&missing), EXIT_FAIL);

    let secret = format!("ghp_{}", "a1".repeat(12));
    let home = ["/", "home", "/alice/creds"].concat();
    let rule_text = format!("cap: uses {secret} at {home}");
    let day_18 = json!({
        "day": "2026-12-18",
        "folded": {"id": "e1", "place": 1},
        "lines": [
            {"at": "20261218T090000Z", "kind": "release", "text": "demo v1.4.0",
             "repo": "demo", "version": "v1.4.0"},
            {"at": "20261218T100000Z", "kind": "landing", "text": "Fix build",
             "repo": "demo", "issue": 12, "pr": 40},
            {"at": "20261218T103000Z", "kind": "landing", "text": "hgl-ai PR #365",
             "repo": "hgl-ai", "pr": 365},
            {"at": "20261218T110000Z", "kind": "deploy", "text": "state a1b2c3d rolled",
             "unit": "state", "version": "a1b2c3d", "hosts": ["host-a"]},
            {"at": "20261218T120000Z", "kind": "rule", "text": rule_text,
             "key": "cap", "revision": 2}
        ]
    });
    store(&c, "day.2026-12-18", day_18).await;
    let day_19 = json!({
        "day": "2026-12-19",
        "folded": {"id": "e2", "place": 2},
        "lines": [{"at": "20261219T080000Z", "kind": "rule", "text": "cap: 4"}],
        "cut": 3
    });
    store(&c, "day.2026-12-19", day_19).await;
    store(&c, "day.2026-12-20", json!({"withdrawn": true})).await;

    let today = status(&c, &["day"]).await.unwrap();
    assert_eq!(today.value["day"], "2026-12-18");
    let lines: Vec<_> = today.text.lines().collect();
    assert_eq!(lines[0], "2026-12-18 (5 lines)");
    assert_eq!(lines[1], "20261218T090000Z release demo v1.4.0");
    assert_eq!(lines[2], "20261218T100000Z landing demo#12: Fix build");
    assert_eq!(lines[3], "20261218T103000Z landing hgl-ai PR #365");
    assert_eq!(lines[4], "20261218T110000Z deploy state a1b2c3d rolled");
    assert!(lines[5].contains("[redacted]"), "{}", lines[5]);
    assert!(!today.text.contains(&secret) && !today.text.contains(&home));
    let json_text = today.value.to_string();
    assert!(!json_text.contains(&secret) && !json_text.contains(&home));

    clock.advance(chrono::Duration::days(1));
    let next = status(&c, &["day"]).await.unwrap();
    assert_eq!(next.value["day"], "2026-12-19");
    assert_eq!(next.value["cut"], 3);
    assert!(next.text.starts_with("2026-12-19 (1 line, 3 cut)\n"));

    let named = status(&c, &["day", "2026-12-18"]).await.unwrap();
    assert_eq!(named.value, today.value);
    assert_eq!(named.text, today.text);

    for absent in ["2026-12-20", "2026-12-21"] {
        let err = status(&c, &["day", absent]).await.unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_FAIL, "{absent}: {err}");
    }
    let bad: [&[&str]; 6] = [
        &["day", "2026-2-5"],
        &["day", "2026-13-01"],
        &["day", "2026-02-30"],
        &["day", "not-a-date"],
        &["day", "--json"],
        &["day", "2026-12-18", "extra"],
    ];
    for opts in bad {
        let why = status(&c, opts).await.unwrap_err();
        assert_eq!(exit_code_for(&why), EXIT_USAGE, "{opts:?}: {why}");
    }
    for sensitive in [secret.as_str(), home.as_str()] {
        let why = status(&c, &["day", sensitive]).await.unwrap_err();
        let msg = why.to_string();
        assert_eq!(exit_code_for(&why), EXIT_USAGE, "{msg}");
        assert!(!msg.contains(sensitive), "{msg}");
        assert!(msg.contains("[redacted]"), "{msg}");
    }
}

#[tokio::test]
async fn status_usual_reads_one_or_all_repos_masks_secrets_and_rejects_bad_input() {
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_USAGE, exit_code_for};
    let (_, c) = context();

    let empty = status(&c, &["usual"]).await.unwrap();
    assert_eq!(empty.value, json!([]));
    assert_eq!(empty.text, "REPO STEP UNIT USUAL COUNT\n");
    let missing = status(&c, &["usual", "demo"]).await.unwrap_err();
    assert_eq!(exit_code_for(&missing), EXIT_FAIL);

    let secret = format!("ghp_{}", "a1".repeat(12));
    let home = ["/", "home", "/alice/creds"].concat();
    let demo = json!({
        "repo": "demo",
        "folded": {"id": "e1", "place": 1},
        "rows": [
            {"state": "CODING", "usual_s": 2400, "count": 5, "recent_s": [2400]},
            {"state": "CODING", "unit": "console", "usual_s": 2100, "count": 3,
             "recent_s": [2100]},
            {"state": "WAITING", "for": "room", "usual_s": 600, "count": 1, "recent_s": [600]}
        ]
    });
    let alpha = json!({
        "repo": "alpha",
        "folded": {"id": format!("id {secret}"), "place": 2},
        "rows": [
            {"state": "BUILDING", "unit": home, "usual_s": 3665, "count": 2, "recent_s": [3665]}
        ]
    });
    let dotted = json!({
        "repo": "my.repo",
        "folded": {"id": "e3", "place": 3},
        "rows": []
    });
    store(&c, "usual.demo", demo).await;
    store(&c, "usual.alpha", alpha).await;
    let key = format!("usual.{}", hgl_ai_state::token("my.repo"));
    store(&c, &key, dotted).await;
    store(&c, "usual.gone", json!({"withdrawn": true})).await;

    let one = status(&c, &["usual", "demo"]).await.unwrap();
    assert_eq!(one.value["repo"], "demo");
    assert_eq!(
        one.text,
        "REPO STEP UNIT USUAL COUNT\n\
         demo CODING (all) 40m 5\n\
         demo CODING console 35m 3\n\
         demo WAITING:room (all) 10m 1\n"
    );

    let dot = status(&c, &["usual", "my.repo"]).await.unwrap();
    assert_eq!(dot.value["repo"], "my.repo");
    assert_eq!(dot.text, "REPO STEP UNIT USUAL COUNT\n");

    let all = status(&c, &["usual"]).await.unwrap();
    let list = all.value.as_array().unwrap();
    let repos: Vec<_> = list.iter().map(|d| d["repo"].as_str().unwrap()).collect();
    assert_eq!(repos, ["alpha", "demo", "my.repo"]);
    assert!(all.text.contains("alpha BUILDING [redacted] 1h1m5s 2\n"));
    assert!(all.text.contains("demo CODING console 35m 3\n"));
    assert!(!all.text.contains(&secret) && !all.text.contains(&home));
    let json_text = all.value.to_string();
    assert!(!json_text.contains(&secret) && !json_text.contains(&home));

    let gone = status(&c, &["usual", "gone"]).await.unwrap_err();
    assert_eq!(exit_code_for(&gone), EXIT_FAIL);

    let bad: [&[&str]; 4] = [
        &["usual", ""],
        &["usual", "--json"],
        &["usual", "demo#1"],
        &["usual", "demo", "extra"],
    ];
    for opts in bad {
        let why = status(&c, opts).await.unwrap_err();
        assert_eq!(exit_code_for(&why), EXIT_USAGE, "{opts:?}: {why}");
    }
    let bad_secret = format!("bad#{secret}");
    for sensitive in [bad_secret.as_str(), home.as_str()] {
        let why = status(&c, &["usual", sensitive]).await.unwrap_err();
        let msg = why.to_string();
        assert_eq!(exit_code_for(&why), EXIT_USAGE, "{msg}");
        assert!(!msg.contains(&secret) && !msg.contains(&home), "{msg}");
        assert!(msg.contains("[redacted]"), "{msg}");
    }
}

fn run_program_with(
    line: &[&str],
    stdin_text: &str,
    env: BTreeMap<OsString, OsString>,
) -> (i32, String, String) {
    use hgl_ai_kit::command::{parse, run_parsed};
    let line = args(line);
    let mut input = stdin_text.as_bytes();
    let parsed = parse(&line, &mut input).map(|mut ctx| {
        ctx.env = env;
        ctx
    });
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_parsed(&Program, &line, parsed, &mut input, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn state_health_checks_settings_credential_and_schemas_offline() {
    use hgl_ai_kit::{
        command::{EXIT_FAIL, EXIT_OK, EXIT_USAGE},
        testing::{hub_process::OwnedDir, schema::Schemas},
    };
    use std::{fs, path::Path};

    let mut schemas = Schemas::built();
    let health_schema = Path::new("contracts/common/health.v1.schema.json");
    let assert_health_v1 = |schemas: &mut Schemas, value: &Value| {
        let errors = schemas.validate(health_schema, value);
        assert!(errors.is_empty(), "{value}: {errors:?}");
    };
    let check_of = |value: &Value, name: &str| {
        value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("missing check {name} in {value}"))
    };

    let dir = OwnedDir::new("state-health").unwrap();
    let cred = dir.path().join("state.nk");
    fs::write(&cred, "placeholder").unwrap();
    let host_file = dir.path().join("host.toml");
    let host_arg = host_file.to_str().unwrap();
    let write_host = |url: &str, path: &Path| {
        let body = format!("[state.hub]\nurl = {url:?}\ncredential = {path:?}\n");
        fs::write(&host_file, body).unwrap();
    };
    let run = |line: &[&str]| run_program_with(line, "", BTreeMap::new());
    let run_env = |line: &[&str], env| run_program_with(line, "", env);
    write_host("nats://127.0.0.1:4222", &cred);

    // Healthy config: both `health` and `state health` pass offline, plain and JSON.
    let mut env = BTreeMap::new();
    env.insert("HGL_AI_RELAY".into(), "hub:4222".into());
    let state_plain = ["state", "health", "--host-file", host_arg];
    let health_json = ["health", "--json", "--host-file", host_arg];
    let state_json = ["state", "health", "--json", "--host-file", host_arg];
    let (code_a, text_a, err_a) = run_env(&["health", "--host-file", host_arg], env.clone());
    let (code_b, text_b, err_b) = run_env(&state_plain, env.clone());
    assert_eq!((code_a, &*err_a), (EXIT_OK, ""));
    assert_eq!((code_b, &*err_b), (EXIT_OK, ""));
    assert_eq!(text_a, text_b);
    let version = env!("CARGO_PKG_VERSION");
    assert!(
        text_a.starts_with(&format!("state {version}\n")),
        "{text_a}"
    );
    assert!(text_a.contains("ok   settings: [state.hub] loaded\n"));
    assert!(text_a.contains("ok   credential: readable\n"));
    assert!(text_a.contains("ok   schemas: "));

    let (code_ja, out_ja, err_ja) = run_env(&health_json, env.clone());
    let (code_jb, out_jb, err_jb) = run_env(&state_json, env);
    assert_eq!((code_ja, &*err_ja), (EXIT_OK, ""));
    assert_eq!((code_jb, &*err_jb), (EXIT_OK, ""));
    let json_a: Value = serde_json::from_str(&out_ja).unwrap();
    let json_b: Value = serde_json::from_str(&out_jb).unwrap();
    assert_eq!(json_a, json_b);
    assert_health_v1(&mut schemas, &json_a);
    assert_eq!(json_a["unit"], "state");
    assert_eq!(json_a["version"], version);
    for name in ["settings", "credential", "schemas"] {
        assert_eq!(check_of(&json_a, name)["level"], "ok", "{json_a}");
    }

    // Missing credential file fails only the `credential` check.
    let missing_cred = dir.path().join("missing.nk");
    write_host("nats://127.0.0.1:4222", &missing_cred);
    for cmd in [&["health"][..], &["state", "health"][..]] {
        let mut plain_args = cmd.to_vec();
        plain_args.extend(["--host-file", host_arg]);
        let (code, out, err) = run(&plain_args);
        assert_eq!(code, EXIT_FAIL, "{cmd:?}");
        assert_eq!(err, "state: a check failed\n");
        assert!(out.contains("ok   settings: "), "{out}");
        assert!(
            out.contains("FAIL credential: ") && out.contains("; fix: "),
            "{out}"
        );
        assert!(out.contains("ok   schemas: "), "{out}");

        plain_args.push("--json");
        let (code, out, err) = run(&plain_args);
        assert_eq!(code, EXIT_FAIL, "{cmd:?}");
        assert_eq!(err, "state: a check failed\n");
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut schemas, &report);
        assert_eq!(check_of(&report, "settings")["level"], "ok");
        assert_eq!(check_of(&report, "credential")["level"], "fail");
        assert!(check_of(&report, "credential")["fix"].is_string());
        assert_eq!(check_of(&report, "schemas")["level"], "ok");
    }

    // Credential pointing to a directory fails `credential`.
    write_host("nats://127.0.0.1:4222", dir.path());
    let (code, out, _) = run(&state_json);
    assert_eq!(code, EXIT_FAIL);
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut schemas, &report);
    assert_eq!(check_of(&report, "credential")["level"], "fail");

    // Symlink to a regular credential file passes; symlink to a directory fails.
    #[cfg(unix)]
    {
        let link_file = dir.path().join("cred-link.nk");
        std::os::unix::fs::symlink(&cred, &link_file).unwrap();
        write_host("nats://127.0.0.1:4222", &link_file);
        let (code, out, _) = run(&state_json);
        assert_eq!(code, EXIT_OK);
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(check_of(&report, "credential")["level"], "ok");

        let link_dir = dir.path().join("dir-link.nk");
        std::os::unix::fs::symlink(dir.path(), &link_dir).unwrap();
        write_host("nats://127.0.0.1:4222", &link_dir);
        let (code, out, _) = run(&state_json);
        assert_eq!(code, EXIT_FAIL);
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(check_of(&report, "credential")["level"], "fail");
    }

    // Missing or bad `[state.hub]` fails `settings` while still verifying `schemas`.
    let missing_file = dir.path().join("absent.toml");
    let missing_arg = missing_file.to_str().unwrap();
    for cmd in [&["health"][..], &["state", "health"][..]] {
        let mut line = cmd.to_vec();
        line.extend(["--json", "--host-file", missing_arg]);
        let (code, out, err) = run(&line);
        assert_eq!(code, EXIT_FAIL, "{cmd:?}");
        assert_eq!(err, "state: a check failed\n");
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut schemas, &report);
        assert_eq!(check_of(&report, "settings")["level"], "fail");
        assert!(check_of(&report, "settings")["fix"].is_string());
        assert_eq!(check_of(&report, "schemas")["level"], "ok");
    }

    for bad_toml in [
        "[other]\nx = 1\n",
        "[state\nbroken",
        "[state.hub]\nurl = \"nats://127.0.0.1:4222\"\n",
        "[state.hub]\nurl = \"nats://127.0.0.1:4222\"\ncredential = \"x\"\nextra = 1\n",
        "[state.hub]\nurl = \"   \"\ncredential = \"x\"\n",
        "[state]\nusual_durations = 0\n[state.hub]\nurl = \"hub\"\ncredential = \"x\"\n",
    ] {
        fs::write(&host_file, bad_toml).unwrap();
        let (code, out, _) = run(&state_json);
        assert_eq!(code, EXIT_FAIL, "{bad_toml:?}");
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut schemas, &report);
        assert_eq!(
            check_of(&report, "settings")["level"],
            "fail",
            "{bad_toml:?}"
        );
        assert_eq!(check_of(&report, "schemas")["level"], "ok", "{bad_toml:?}");
    }
    // The last of them. The service names it, and does not start.
    let (code, _, err) = run(&["serve", "--host-file", host_arg]);
    assert_eq!(code, EXIT_FAIL);
    assert!(err.contains("usual_durations is 0"), "{err}");

    // Configured URL (including password-only userinfo) is never echoed in either format.
    let secret = "pw".repeat(8);
    for url in [
        format!("nats://user:{secret}@127.0.0.1:4222"),
        format!("nats://:{secret}@127.0.0.1:4222"),
    ] {
        write_host(&url, &cred);
        for cmd in [&state_plain[..], &state_json[..]] {
            let (code, out, _) = run(cmd);
            assert_eq!(code, EXIT_OK);
            assert!(!out.contains(&secret), "{out}");
            assert!(!out.contains("127.0.0.1:4222"), "{out}");
        }
    }

    // `state health` rejects extra arguments and `--request` with Usage (exit 2).
    let (code, out, err) = run(&["state", "health", "extra", "--host-file", host_arg]);
    assert_eq!((code, &*out), (EXIT_USAGE, ""));
    assert!(!err.is_empty());

    let req_args = ["state", "health", "--request", "-", "--host-file", host_arg];
    let (code, out, err) = run_program_with(&req_args, "{}", BTreeMap::new());
    assert_eq!((code, &*out), (EXIT_USAGE, ""));
    assert!(!err.is_empty());
}

#[tokio::test]
async fn status_hosts_reads_all_or_one_host_summarizes_load_unreadable_and_masks_secrets() {
    let (bus, c) = context();

    // Empty hub returns an empty host list for both all-hosts and single-host queries.
    for opts in [&["hosts"][..], &["hosts", "--host", "host-a"][..]] {
        let empty = status(&c, opts).await.unwrap();
        assert_eq!(
            empty.value,
            json!({"hosts": [], "unreadable": 0, "errors": []}),
            "{opts:?}"
        );
        assert_eq!(
            empty.text, "HOST POWER DRAIN SEATS MEMCAP FREE UPDATED\n0 hosts (0 unreadable)\n",
            "{opts:?}"
        );
    }

    let secret = format!("ghp_{}", "a1".repeat(12));
    let home = ["/", "home", "/alice/creds"].concat();
    let host_a = json!({
        "host": "host-a",
        "boot": "20261218T040000Z",
        "power": {"state": "awake"},
        "memcap_gb": 64,
        "work_root_free_gb": 812,
        "free_measured": true,
        "updated_at": "20261218T120000Z",
        "bridge": {"id": "b1", "pid": 10, "upgrading": false, "running_version": secret},
        "seats": [{
            "seat": "legacy-1",
            "role": "implementor",
            "runtime": "codex",
            "family": "gpt",
            "model": "m"
        }],
        "folded": {"id": "e1", "place": 1}
    });
    let host_b = json!({
        "host": "host-b",
        "boot": "20261218T040000Z",
        "power": {"state": "sleeping", "since": 100, "grace_until": 200},
        "drain": {"hold": 6, "boot": "20261218T040000Z", "outcome": "stopped"},
        "bridge": {"id": "b2", "pid": 42, "upgrading": true, "running_version": home},
        "memcap_gb": 32,
        "work_root_free_gb": 0,
        "free_measured": true,
        "updated_at": "20261218T110000Z",
        "folded": {"id": "e2", "place": 2}
    });
    let host_c = json!({
        "host": "host-c",
        "boot": "20261218T080000Z",
        "work_root_free_gb": 0,
        "free_measured": false,
        "bridge": {
            "id": "b3",
            "pid": 99,
            "upgrading": false,
            "draining_since": "20261218T050000Z"
        },
        "drain": {"hold": 2, "boot": "20261218T040000Z", "outcome": "stopped"},
        "folded": {"id": "e3", "place": 3}
    });
    store(&c, "host.host-a", host_a).await;
    store(&c, "host.host-b", host_b).await;
    store(&c, "host.host-c", host_c).await;
    store(&c, "host.gone", json!({"withdrawn": true})).await;
    store(&c, "host.bad-shape", json!("corrupt")).await;
    let bad_mismatch = json!({"host": "other", "folded": {"id": "e9", "place": 9}});
    store(&c, "host.bad-mismatch", bad_mismatch).await;
    let bad_seats = json!({
        "host": "bad-seats",
        "seats": [{}],
        "folded": {"id": "e10", "place": 10}
    });
    store(&c, "host.bad-seats", bad_seats).await;
    let bad_bridge = json!({
        "host": "bad-bridge",
        "bridge": {"id": "b", "pid": 1, "upgrading": "yes"},
        "folded": {"id": "e11", "place": 11}
    });
    store(&c, "host.bad-bridge", bad_bridge).await;

    // Two live v3 seats on host-a (one active, one idle) plus cleared/released workers.
    let active_seat = json!({
        "parts": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
        "role": "implementor",
        "host": "host-a",
        "runtime": "codex",
        "family": "gpt",
        "model": "gpt-6.1-sol",
        "state": "busy",
        "task": {"repo": "demo", "issue": 12},
        "binding": {"number": 1, "host": "host-a", "account": "a1", "model": "gpt-6.1-sol"},
        "turn": {"started_at": "20261218T100000Z", "task": {"repo": "demo", "issue": 12}},
        "folded": {"id": "e4", "place": 4}
    });
    let idle_seat = json!({
        "parts": {"kind": "control", "name": "triage"},
        "role": "triage",
        "host": "host-a",
        "runtime": "agy",
        "family": "gemini",
        "model": "gemini-4-neon",
        "state": "idle",
        "folded": {"id": "e5", "place": 5}
    });
    let cleared_seat = json!({
        "parts": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 99},
        "role": "implementor",
        "host": "host-a",
        "runtime": "codex",
        "family": "gpt",
        "model": "gpt-6.1-sol",
        "state": "cleared",
        "task": {"repo": "demo", "issue": 99},
        "binding": {"number": 1, "host": "host-a", "account": "a1", "model": "gpt-6.1-sol"},
        "folded": {"id": "e6", "place": 6}
    });
    let released_seat = json!({
        "parts": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 98},
        "role": "implementor",
        "host": "host-a",
        "runtime": "codex",
        "family": "gpt",
        "model": "gpt-6.1-sol",
        "state": "released",
        "task": {"repo": "demo", "issue": 98},
        "binding": {"number": 1, "host": "host-a", "account": "a1", "model": "gpt-6.1-sol"},
        "folded": {"id": "e7", "place": 7}
    });
    store(&c, "seat.worker.impl.demo.12", active_seat).await;
    store(&c, "seat.control.triage", idle_seat).await;
    store(&c, "seat.worker.impl.demo.99", cleared_seat).await;
    store(&c, "seat.worker.impl.demo.98", released_seat).await;

    // `--host` reads only the single host key (never `doc.state.host.*`).
    let allowed = ["doc.state.host.host-a".into(), "doc.state.seat.>".into()];
    bus.reads("single-reader", &allowed);
    let reader = bus.connect("single-reader");
    let cmd = args(&["status", "hosts", "--host", "host-a"]);
    let one = command::run(&reader, &cmd).await.unwrap();
    let refused = bus.refused_reads();
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(one.value["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(one.value["hosts"][0]["host"], "host-a");
    assert_eq!(one.value["hosts"][0]["active_seats"], 1);
    assert_eq!(one.value["hosts"][0]["seats"], 3);
    assert_eq!(one.value["unreadable"], 0);
    let one_text = &one.text;
    assert!(one_text.contains("\n1 host (0 unreadable)\n"), "{one_text}");

    // A corrupt seat document is reported by `status hosts` (both all and `--host`).
    store(&c, "seat.bad-seat", json!("corrupt")).await;

    let all = status(&c, &["hosts"]).await.unwrap();
    let hosts = all.value["hosts"].as_array().unwrap();
    let names: Vec<_> = hosts.iter().map(|h| h["host"].as_str().unwrap()).collect();
    assert_eq!(names, ["host-a", "host-b", "host-c"]);
    assert_eq!(hosts[0]["power"], "awake");
    assert_eq!(hosts[0]["drain"], Value::Null);
    assert_eq!(hosts[0]["active_seats"], 1);
    assert_eq!(hosts[0]["seats"], 3);
    assert_eq!(hosts[0]["memcap_gb"], 64);
    assert_eq!(hosts[0]["work_root_free_gb"], 812);
    assert_eq!(hosts[1]["power"], "sleeping");
    assert_eq!(hosts[1]["drain"], "stopped");
    assert_eq!(hosts[1]["upgrading"], true);
    assert_eq!(hosts[1]["work_root_free_gb"], 0);
    assert_eq!(hosts[2]["power"], "awake");
    assert_eq!(hosts[2]["drain"], Value::Null);
    assert_eq!(hosts[2]["memcap_gb"], Value::Null);
    assert_eq!(hosts[2]["work_root_free_gb"], Value::Null);

    assert_eq!(all.value["unreadable"], 5);
    let err_keys: Vec<_> = all.value["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["key"].as_str().unwrap())
        .collect();
    let wanted_errs = [
        "doc.state.host.bad-bridge",
        "doc.state.host.bad-mismatch",
        "doc.state.host.bad-seats",
        "doc.state.host.bad-shape",
        "doc.state.seat.bad-seat",
    ];
    assert_eq!(err_keys, wanted_errs);

    let lines: Vec<_> = all.text.lines().collect();
    let expected_b = "host-b sleeping stopped 0/0 32G 0G 20261218T110000Z";
    assert_eq!(lines[0], "HOST POWER DRAIN SEATS MEMCAP FREE UPDATED");
    assert_eq!(lines[1], "host-a awake - 1/3 64G 812G 20261218T120000Z");
    assert_eq!(lines[2], expected_b);
    assert_eq!(lines[3], "host-c awake - 0/0 - unknown -");
    assert_eq!(lines[4], "3 hosts (5 unreadable)");
    let all_text = &all.text;
    for key in wanted_errs {
        let want = format!("warning: unreadable document {key}: ");
        assert!(all_text.contains(&want), "{want}: {all_text}");
    }
    assert!(!all.text.contains(&secret) && !all.text.contains(&home));
    let json_text = all.value.to_string();
    assert!(!json_text.contains(&secret) && !json_text.contains(&home));
    assert!(json_text.contains("[redacted]"), "{json_text}");

    let one_with_bad_seat = status(&c, &["hosts", "--host", "host-a"]).await.unwrap();
    assert_eq!(one_with_bad_seat.value["unreadable"], 1);
    assert_eq!(
        one_with_bad_seat.value["errors"][0]["key"],
        "doc.state.seat.bad-seat"
    );

    // `--host` targeting a withdrawn host returns empty; targeting an unreadable one reports it.
    let gone = status(&c, &["hosts", "--host", "gone"]).await.unwrap();
    assert_eq!(gone.value["hosts"], json!([]));
    assert_eq!(gone.value["unreadable"], 0);

    let bad = status(&c, &["hosts", "--host", "bad-shape"]).await.unwrap();
    assert_eq!(bad.value["hosts"], json!([]));
    assert_eq!(bad.value["unreadable"], 1);
    assert_eq!(bad.value["errors"][0]["key"], "doc.state.host.bad-shape");
    let bad_text = &bad.text;
    assert!(bad_text.contains("0 hosts (1 unreadable)\n"), "{bad_text}");
}

#[tokio::test]
async fn status_hosts_and_seats_validate_arguments_before_querying_the_hub() {
    use hgl_ai_kit::command::{EXIT_USAGE, exit_code_for};

    let (bus, _) = context();
    bus.reads("nobody", &[]);
    let nobody = bus.connect("nobody");

    let refused: [&[&str]; 25] = [
        &["hosts", "--host"],
        &["hosts", "--host", ""],
        &["hosts", "--host", "BAD"],
        &["hosts", "--host", "-bad"],
        &["hosts", "--host", "bad_host"],
        &["hosts", "--host", "--other"],
        &["hosts", "--host", "host-a", "--host", "host-b"],
        &["hosts", "--role", "implementor"],
        &["hosts", "--unknown", "x"],
        &["hosts", "host-a"],
        &["hosts", "--host", "host-a", "extra"],
        &["seats", "--host"],
        &["seats", "--role"],
        &["seats", "--host", ""],
        &["seats", "--host", "BAD"],
        &["seats", "--host", "--role"],
        &["seats", "--role", ""],
        &["seats", "--role", "bogus"],
        &["seats", "--role", "impl"],
        &["seats", "--role", "--host"],
        &["seats", "--host", "host-a", "--host", "host-b"],
        &["seats", "--role", "implementor", "--role", "reviewer"],
        &["seats", "--unknown", "x"],
        &["seats", "extra"],
        &["seats", "--host", "host-a", "extra"],
    ];
    for opts in refused {
        let line = args(&[&["status"][..], opts].concat());
        let why = command::run(&nobody, &line).await.unwrap_err();
        assert_eq!(exit_code_for(&why), EXIT_USAGE, "{opts:?}: {why}");
    }
    assert!(bus.refused_reads().is_empty());

    // Sensitive values in invalid flags or positional arguments are redacted.
    let secret = format!("ghp_{}", "a1".repeat(12));
    let home = ["/", "home", "/alice/creds"].concat();
    let bad_args: [&[&str]; 4] = [
        &["hosts", "--host"],
        &["hosts"],
        &["seats", "--host"],
        &["seats", "--role"],
    ];
    for prefix in bad_args {
        for sensitive in [secret.as_str(), home.as_str()] {
            let line = args(&[&["status"][..], prefix, &[sensitive][..]].concat());
            let why = command::run(&nobody, &line).await.unwrap_err();
            let msg = why.to_string();
            assert_eq!(exit_code_for(&why), EXIT_USAGE, "{prefix:?}: {msg}");
            assert!(!msg.contains(sensitive), "{prefix:?}: {msg}");
            assert!(msg.contains("[redacted]"), "{prefix:?}: {msg}");
        }
    }
    assert!(bus.refused_reads().is_empty());

    // CLI entry rejects bad flags with EXIT_USAGE before loading any host file or hub.
    for cli in [
        &["status", "hosts", "--host", "BAD"][..],
        &["status", "hosts", "--json", "extra"][..],
        &["status", "seats", "--role", "bogus"][..],
        &["status", "seats", "--json", "--host", "a", "--host", "b"][..],
    ] {
        let (code, out, err) = run_program_with(cli, "", BTreeMap::new());
        assert_eq!((code, &*out), (EXIT_USAGE, ""), "{cli:?}");
        assert!(!err.is_empty(), "{cli:?}");
    }
}

#[path = "support/builds.rs"]
mod builds;
#[path = "support/identity.rs"]
mod identity;

// msg assigns a distinct envelope ID to each place. Compare every prefix
// with a restart from the previous save and a fold of the entire index.
async fn replay_steps(events: &[Value]) -> Vec<BTreeMap<String, Value>> {
    let (_, live) = context();
    let (_, saved) = context();
    let (_, full) = context();
    let p = Projector::default();
    let mut snapshots = Vec::new();
    for (event, seq) in events.iter().zip(1..) {
        apply(&p, &live, event.clone(), seq).await;
        apply(&Projector::saving_every(1), &saved, event.clone(), seq).await;
        apply(&Projector::default(), &full, event.clone(), seq).await;
        let snapshot = picture(&live).await;
        assert_eq!(picture(&saved).await, snapshot, "restart at {seq}");
        assert_eq!(picture(&full).await, snapshot, "replay at {seq}");
        snapshots.push(snapshot);
    }
    snapshots
}
include!("../../../ci/v3-unit.rs");

#[tokio::test]
async fn regression_copy_failure_defers_the_same_rebuild() {
    recover_deferred_rebuild(false).await;
}

#[tokio::test]
async fn terminal_writer_result_supersedes_a_restored_pending_journal() {
    recover_deferred_rebuild(true).await;
}

async fn recover_deferred_rebuild(restore_pending: bool) {
    let (bus, c) = context();
    let p = Projector::default();
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 1).await;
    let key = "doc.state.pr.hgl-ai.2410";
    saved::overwrite(&c, "pr.hgl-ai.2410", json!({"damaged":true})).await;
    let req = msg(example("override.state.v1", "rebuild"), 2);
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    // Existing unreadable copy forces an update, even for the first result.
    let copy = "doc.state.rebuild-copy.event-2";
    c.hub.doc_create(copy, json!({})).await.unwrap();
    for _ in 0..9 {
        bus.cut(copy, 0);
    }
    let result = p.way_or_later(&c, &req, &ov).await;
    assert!(result.is_none(), "{result:?}");
    let written = c.hub.doc_get(key).await.unwrap().unwrap();
    assert_eq!(
        get(&c, "rebuild.event-2").await["change"]["revision"],
        written.revision.0
    );
    // The next projection also encounters the rejection while taking over.
    apply(&p, &c, saved::issue(18), 3).await;
    assert_eq!(
        get(&c, "event.writer").await["repair"]["change"]["revision"],
        written.revision.0
    );
    let journal = "doc.state.rebuild.event-2";
    let at = c.hub.doc_get(journal).await.unwrap().unwrap().revision;
    let mut latest = written.revision;
    if restore_pending {
        let mut later = example("evt.forge.pr.v1", "read");
        later["body"]["draft"] = json!(true);
        apply(&p, &c, later, 4).await;
        latest = c.hub.doc_get(key).await.unwrap().unwrap().revision;
        assert!(latest > written.revision);
        let pending = bus
            .writes()
            .into_iter()
            .find(|w| w.name == journal)
            .unwrap()
            .value;
        assert!(pending["change"]["revision"].is_null());
        c.hub.doc_update(journal, pending, at).await.unwrap();
        // A new projection takes over before the request returns.
        apply(&Projector::default(), &c, saved::issue(19), 5).await;
    } else {
        c.hub.doc_delete(journal, at).await.unwrap();
        // Recovery already knows the answer even when replay would fail.
        c.hub
            .doc_create(&format!("doc.state.event.{:020}", 4), json!({}))
            .await
            .unwrap();
    }
    let result = p.way_or_later(&c, &req, &ov).await;
    let Some(hgl_ai_kit::WayOutcome::Done(change)) = result else {
        panic!("{result:?}")
    };
    assert_eq!(change.revision, Some(written.revision.0));
    for name in [journal, copy] {
        let doc = c.hub.doc_get(name).await.unwrap().unwrap();
        assert_eq!(doc.value["change"]["revision"], written.revision.0);
    }
    assert_eq!(c.hub.doc_get(key).await.unwrap().unwrap().revision, latest);
}

#[tokio::test]
async fn regression_request_error_keeps_the_sent_id() {
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.*.override", &["operator"]);
    let hub = rejection::RejectOnce::new(Arc::new(bus.connect("operator")));
    for explicit in [false, true] {
        let mut line = args(&[
            "state",
            "override",
            "rebuild",
            "pr.hgl-ai.2410",
            "--reason",
            "repair",
        ]);
        if explicit {
            line.extend(args(&["--id", "chosen"]));
        }
        hub.arm("reply reader");
        let before = bus.stored().len();
        let (result, ()) = tokio::join!(command::run(hub.as_ref(), &line), async {
            bus.until(|h| h.stored().len() > before).await;
            clock.advance(chrono::Duration::minutes(5));
        });
        let err = result.unwrap_err();
        let sent = bus.stored()[before].decode().unwrap().env.id;
        assert!(hgl_ai_kit::hub::is_id(&sent));
        if explicit {
            assert_eq!(sent, "chosen");
        }
        let value = &err
            .downcast_ref::<hgl_ai_kit::command::WithValue>()
            .unwrap()
            .value;
        assert_eq!(value["id"], sent);
        assert_eq!(value["outcome"], "unknown");
        assert!(value["cause"].as_str().unwrap().contains("reply reader"));
        let text = err.to_string();
        assert!(
            text.contains("unknown")
                && text.contains("reply reader")
                && text.contains(&format!("--id {sent}"))
        );
    }
}

#[tokio::test]
async fn regression_index_error_names_the_entry() {
    for missing in [false, true] {
        let (bus, c) = context();
        let key = format!("doc.state.event.{:020}", 42);
        let rev = c
            .hub
            .doc_create(&key, json!({"env":{},"body":{"private":"secret"}}))
            .await
            .unwrap();
        let gate = bus.gate("keys:doc.state.event.");
        let (result, ()) = tokio::join!(hgl_ai_state::start(c.hub.clone()), async {
            gate.reached().await;
            if missing {
                c.hub.doc_delete(&key, rev).await.unwrap();
            }
            gate.open();
        });
        let why = result.err().unwrap().to_string();
        assert!(why.contains(&key) && why.contains("EVT 42"), "{why}");
        assert!(
            why.contains(if missing {
                "missing event"
            } else {
                "missing field"
            }),
            "{why}"
        );
        assert!(!why.contains("secret"));
    }
}

#[tokio::test]
async fn no_answer_reports_the_id_assigned_by_the_hub() {
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.*.override", &["operator"]);
    let hub = rejection::RejectOnce::new(Arc::new(bus.connect("operator")));
    hub.arm("assign request id");
    let line = args(&[
        "state",
        "override",
        "rebuild",
        "pr.hgl-ai.2410",
        "--id",
        "local",
        "--reason",
        "repair",
    ]);
    let (result, ()) = tokio::join!(command::run(hub.as_ref(), &line), async {
        bus.until(|h| !h.stored().is_empty()).await;
        clock.advance(chrono::Duration::minutes(5));
    });
    let err = result.unwrap_err();
    assert!(err.to_string().contains("--id assigned"), "{err}");
    assert_eq!(
        err.downcast_ref::<hgl_ai_kit::command::WithValue>()
            .unwrap()
            .value["id"],
        "assigned"
    );
}

#[tokio::test]
async fn an_override_refused_at_publication_has_no_retry_id() {
    let (bus, _) = MemoryHub::scripted();
    let operator = bus.connect("operator");
    let line = args(&[
        "state",
        "override",
        "rebuild",
        "pr.hgl-ai.2410",
        "--reason",
        "repair",
    ]);
    for why in ["no right", "no responder"] {
        let err = command::run(&operator, &line).await.unwrap_err();
        assert!(
            err.is::<hgl_ai_kit::HubError>() && err.to_string().contains(why),
            "{err}"
        );
        assert!(bus.stored().is_empty());
        bus.only("req.*.override", &["operator"]);
        bus.answered_by(&[]);
    }
}

#[tokio::test]
async fn closed_tree_stops_at_close_and_expires_on_replay() {
    use hgl_ai_kit::Hub;
    let Expiry {
        c,
        clock,
        rules,
        rev,
        ..
    } = expiry().await;
    let p = Projector::default();
    let host = example("evt.bridge.host.v1", "host");
    let mut closed = example("evt.forge.issue.v1", "closed");
    closed["env"]["about"]["repo"] = json!("demo");
    closed["body"]["number"] = json!(7);
    apply(&p, &c, host.clone(), 1).await;
    apply(&p, &c, closed, 2).await;
    let key = "timeline.demo.7";
    let end = get(&c, key).await;
    assert_eq!(end["rows"][1]["state"], "DONE");
    apply(&p, &c, host.clone(), 3).await;
    assert_eq!(get(&c, key).await, end);
    clock.advance(chrono::Duration::minutes(5));
    // A different fold has no saved picture and reads the whole index.
    let restarted = Projector::saving_as("replay", 1);
    for (projector, n) in [(&p, 4), (&restarted, 5)] {
        apply(projector, &c, host.clone(), n).await;
        assert!(
            c.hub
                .doc_get("doc.state.timeline.demo.7")
                .await
                .unwrap()
                .is_none()
        );
        let shown = status(&c, &["demo#7"]).await.unwrap();
        assert_eq!(shown.value["task"]["folded"]["place"], n);
        let error = command::run(c.hub.as_ref(), &["get".into(), key.into()])
            .await
            .unwrap_err();
        assert_eq!(shown.value["why"], error.to_string());
    }
    rules
        .doc_update("doc.rules.rules", json!({"timeline_kept":"1h"}), rev)
        .await
        .unwrap();
    apply(&restarted, &c, host, 6).await;
    assert_eq!(get(&c, key).await, end);
}

#[tokio::test]
async fn repository_reads_use_whole_tokens_before_limiting() {
    let (_, mut c) = context();
    let hub = rejection::RejectOnce::new(c.hub.clone());
    c.hub = hub.clone();
    for n in [10, 2] {
        store(
            &c,
            &format!("task.a_2eb.{n}"),
            json!({"repo":"a.b","issue":n}),
        )
        .await;
        store(&c, &format!("pr.demo.{n}"), json!({})).await;
    }
    store(&c, "task.other.3", json!({"repo":"other","issue":3})).await;
    hub.take_reads();
    let result = status(&c, &["--repo", "a.b", "--limit", "1"])
        .await
        .unwrap();
    assert!(result.text.contains("a.b#2"));
    let reads = hub.take_reads();
    assert!(
        reads.contains(&"list:doc.state.task.a_2eb.".into()),
        "{reads:?}"
    );
    assert!(!reads.contains(&"doc.state.task.other.3".into()));
    for (prefix, under, expected) in [
        ("demo.", "demo.", "pr.demo.10\n"),
        ("demo.2", "demo.", "pr.demo.2\n"),
        ("dem", "", "pr.demo.10\n"),
        ("demo.*.", "demo.", ""),
        ("*.demo.", "", ""),
    ] {
        let result = listed(&c, &["pr", "--prefix", prefix, "--limit", "1"])
            .await
            .unwrap();
        assert_eq!(result.text, expected);
        assert!(
            hub.take_reads()
                .contains(&format!("list:doc.state.pr.{under}"))
        );
    }
}
