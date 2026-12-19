//! Exercise the unit and each of its neighbours on the kit's hub in memory.
use hgl_ai_coordinator::{Dispatch, Notes, Worker};
use hgl_ai_kit::{
    Ctx, Draft, Handled, Hub, Message, Place, Reply, Service, Unit,
    testing::{
        contract,
        player::{Fixtures, PLAYED_SEAT, Player, UnitToml},
    },
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

fn manifest() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("unit.toml")
}
fn contracts() -> Vec<PathBuf> {
    let root = manifest().parent().unwrap().join("../../contracts");
    [
        "common",
        "lander",
        "coordinator",
        "forge",
        "bridge",
        "state",
        "usage",
        "rules",
        "roles",
    ]
    .map(|name| root.join(name))
    .into()
}
fn example(path: &str) -> Value {
    let path = manifest()
        .parent()
        .unwrap()
        .join("../../contracts")
        .join(path);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn labelled() -> Value {
    example("forge/evt.forge.issue.v1.examples/ok/labelled.json")
}

fn fixtures(player: &mut Player) {
    let event = labelled();
    let mut ready = example("state/doc.state.task.v1.examples/ok/ready.json");
    ready["issue"] = event["body"]["number"].clone();
    let mut rules = example("rules/doc.rules.v2.examples/ok/v3-accounts-mix-and-holds.json");
    rules["mix"][0]["class"] = json!("complex");
    let mut f = Fixtures::new()
        .doc("doc.state.task.v1", "ready", ready)
        .doc("doc.rules.v2", "rules", rules.clone())
        .doc(
            "doc.bridge.seat.v2",
            "control.designer",
            example("bridge/doc.bridge.seat.v2.examples/ok/control-seat.json"),
        )
        .reply("req.bridge.bind.v1", Reply::done());
    for (i, (name, a)) in rules["accounts"].as_object().unwrap().iter().enumerate() {
        let mut usage =
            example("usage/doc.usage.account.v1.examples/ok/v3-login-under-a-second-user.json");
        usage["login"] = json!(name);
        usage["account"] = json!(format!("{i:012x}"));
        for field in ["host", "runtime", "user"] {
            usage[field] = a[field].clone();
        }
        let key = format!("{}.{i:012x}", a["runtime"].as_str().unwrap());
        f = f.doc("doc.usage.account.v1", &key, usage);
    }
    player.fixtures = f;
}

// #2493: the player stands for the worker inbox. Verify the parts and
// decision at delivery, and pass the draft through the kit's note checks.
struct Inbox(bool);
#[async_trait::async_trait]
impl Notes for Inbox {
    async fn send(&self, hub: &dyn Hub, w: &Worker, note: Draft) -> anyhow::Result<()> {
        let step = note.about.as_ref().unwrap().step.as_ref().unwrap();
        let decision = hub.fetch(step).await?.unwrap();
        assert_eq!(decision.body["binding"]["worker"], w.parts());
        if self.0 {
            anyhow::bail!("inbox unavailable");
        }
        let (env, body) = note.clone().stamp("coordinator", hub.clock().as_ref());
        assert_eq!(env.kind, "note.assign");
        assert_eq!(body["class"], "complex");
        assert_eq!(w.role, "impl");
        let about = env.about.as_ref().unwrap();
        assert_eq!(Some(w.task.issue), about.issue);
        assert_eq!(Some(&w.task.repo), about.repo.as_ref());
        assert!(step.starts_with("route-"));
        hub.send_note(PLAYED_SEAT, note).await?;
        Ok(())
    }
}

fn dispatch() -> Dispatch {
    let rules = example("rules/doc.rules.v2.examples/ok/v3-accounts-mix-and-holds.json");
    let families = rules["mix"][0]["models"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, m)| (m["model"].as_str().unwrap().into(), format!("family-{i}")))
        .collect();
    Dispatch {
        families,
        bind_seconds: 30,
        notes: Arc::new(Inbox(false)),
    }
}

#[tokio::test]
async fn service_plays_examples() {
    contract::service_with(&contracts(), &manifest(), fixtures, |hub| async move {
        let now = hub.clock().now();
        dispatch()
            .start(
                Service::new("coordinator", env!("CARGO_PKG_VERSION"), hub)
                    .boot(now, None)
                    .started(now),
            )
            .await
    })
    .await
    .assert_clean();
}

async fn setup() -> (Player, UnitToml, Ctx, Message) {
    let mut p = Player::new(&contracts()).unwrap();
    let unit = UnitToml::load(&manifest()).unwrap();
    p.limit_reads(&unit);
    fixtures(&mut p);
    assert_eq!(p.supply_docs(&unit).await, Vec::<String>::new());
    let ctx = Ctx {
        hub: p.connect("coordinator"),
        unit: "coordinator".into(),
    };
    let message = Message::decode(
        &serde_json::to_vec(&labelled()).unwrap(),
        Place::new("EVT", 1),
    )
    .unwrap();
    (p, unit, ctx, message)
}

#[tokio::test]
async fn replay_after_exact_write_keeps_the_last_slot_without_a_tree() {
    for (point, after) in [
        ("evt.coordinator.decision", 0),
        ("worker delivery", 0),
        ("doc.coordinator.pool", 1),
    ] {
        let (mut p, unit, ctx, m) = setup().await;
        let answering = p.answer_requests(&unit).await;
        let mut d = dispatch();
        if point == "worker delivery" {
            d.notes = Arc::new(Inbox(true));
        } else {
            p.hub.cut(point, after);
        }
        let first = d.handle(&ctx, &m).await;
        assert!(
            matches!(first, Handled::Stuck(_)),
            "{point} {first:?} {:?}",
            p.hub.sent_calls()
        );
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        let messages: Vec<_> = p.hub.stored().iter().map(|s| s.decode().unwrap()).collect();
        let kinds: Vec<_> = messages.iter().map(|m| m.env.kind.as_str()).collect();
        let decision = messages
            .iter()
            .find(|m| m.env.kind == "evt.coordinator.decision")
            .unwrap();
        let step = &decision.env.id;
        assert_eq!(
            kinds
                .iter()
                .filter(|k| **k == "evt.coordinator.decision")
                .count(),
            1
        );
        assert_eq!(kinds.iter().filter(|k| **k == "note.assign").count(), 1);
        assert_eq!(kinds.first(), Some(&"req.bridge.bind"));
        assert_eq!(kinds.last(), Some(&"note.assign"));
        assert_eq!(
            messages
                .last()
                .unwrap()
                .env
                .about
                .as_ref()
                .unwrap()
                .step
                .as_ref(),
            Some(step)
        );
        for bind in messages.iter().filter(|m| m.env.kind == "req.bridge.bind") {
            assert_eq!(bind.body["step"], *step);
            for k in ["worker", "host", "account", "model", "number"] {
                assert_eq!(bind.body[k], decision.body["binding"][k]);
            }
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

async fn revise(p: &Player, unit: &str, key: &str, edit: impl FnOnce(&mut Value)) {
    let h = p.connect(unit);
    let mut d = h.doc_get(key).await.unwrap().unwrap();
    edit(&mut d.value);
    h.doc_update(key, d.value, d.revision).await.unwrap();
}

#[tokio::test]
async fn no_independent_final_review_parks_the_task_and_names_the_reason() {
    let (mut p, unit, ctx, m) = setup().await;
    let mut d = dispatch();
    for family in d.families.values_mut() {
        *family = "only".into();
    }
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let stored = p.hub.stored();
    assert_eq!(stored.len(), 1);
    let decision = stored[0].decode().unwrap();
    assert_eq!(decision.body["action"], "park");
    let why = decision.body["reason"].as_str().unwrap();
    assert!(
        why.contains("review-final") && why.contains("only"),
        "{why}"
    );
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

async fn next_task(p: &Player, m: &Message) -> Message {
    let mut second = m.clone();
    second.place.seq = 2;
    second.env.id.push('x');
    second.body["number"] = json!(1234);
    revise(p, "state", "doc.state.task.ready", |r| {
        r["folded"]["place"] = json!(2);
        r["issue"] = second.body["number"].clone();
    })
    .await;
    second
}

#[tokio::test]
async fn a_refused_bind_releases_the_last_slot_without_a_decision_or_note() {
    let (mut p, unit, ctx, m) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("turn running"));
    let answering = p.answer_requests(&unit).await;
    assert_eq!(
        dispatch().handle(&ctx, &m).await,
        Handled::Refused("turn running".into())
    );
    // Redelivery after the rollback cannot revive the refused step.
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(p.hub.stored().len(), 1);
    assert_eq!(p.hub.stored()[0].subject, "req.bridge.bind");
    assert!(answering.findings().is_empty());
    drop(answering);

    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let answering = p.answer_requests(&unit).await;
    let second = next_task(&p, &m).await;
    assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    let last = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(last.env.kind, "note.assign");
    assert_eq!(
        last.env.about.unwrap().issue,
        second.body["number"].as_u64()
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_unanswered_bind_reserves_room_and_retries_the_same_step_with_a_fresh_id() {
    let (p, unit, ctx, m) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    let d = dispatch();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub
            .until(|h| h.stored().iter().any(|s| s.subject == "req.bridge.bind"))
            .await;
        let request = p.hub.stored()[0].decode().unwrap();
        p.clock.set(request.env.until.unwrap());
    });
    assert!(matches!(outcome, Handled::Stuck(_)));
    assert_eq!(p.hub.stored().len(), 1);

    let answering = p.answer_requests(&unit).await;
    let second = next_task(&p, &m).await;
    assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
    let parked = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(parked.body["action"], "park");
    assert!(
        parked.body["reason"]
            .as_str()
            .unwrap()
            .contains("tasks in hand")
    );
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let log = p.hub.stored();
    let binds: Vec<_> = log
        .iter()
        .filter(|s| s.subject == "req.bridge.bind")
        .map(|s| s.decode().unwrap())
        .collect();
    assert_eq!(binds.len(), 2);
    assert_ne!(binds[0].env.id, binds[1].env.id);
    assert_eq!(binds[0].body, binds[1].body);
    let note = log.last().unwrap().decode().unwrap();
    assert_eq!(note.env.kind, "note.assign");
    assert_eq!(
        note.env.about.unwrap().step.as_deref(),
        binds[0].body["step"].as_str()
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn pending_holder_is_exempt_from_rotation_on_resend_and_recheck() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    p.hub.cut("evt.coordinator.decision", 0);
    assert!(matches!(
        dispatch().handle(&ctx, &m).await,
        Handled::Stuck(_)
    ));
    revise(&p, "rules", "doc.rules.rules", |r| r["mix"] = json!([])).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let calls = p.hub.sent_calls();
    assert_eq!(calls[0].0, "req.bridge.bind");
    assert_eq!(calls[1].0, "req.bridge.bind");
    assert_ne!(calls[0].1, calls[1].1);
    assert_eq!(calls[2].0, "evt.coordinator.decision");
    assert_eq!(calls[3].0, format!("note.{PLAYED_SEAT}"));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_delayed_picture_cannot_free_the_last_slot() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["folded"]["place"] = json!(0)
    })
    .await;
    assert!(matches!(
        dispatch().handle(&ctx, &m).await,
        Handled::Stuck(_)
    ));
    assert!(p.hub.stored().is_empty());
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["folded"]["place"] = json!(1)
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let second = next_task(&p, &m).await;
    assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    let last = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(last.body["action"], "park");
    assert!(
        last.body["reason"]
            .as_str()
            .unwrap()
            .contains("tasks in hand")
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_unskipped_label_is_ordered_only_against_labels_for_its_task() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["folded"]["place"] = json!(0)
    })
    .await;
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
    let mut close = m.clone();
    close.place.seq = 2;
    close.env.id.push('x');
    close.body = json!({"kind":"issue-closed","number":1234,"closed_at":"2026-12-18T10:00:00Z"});
    assert_eq!(d.handle(&ctx, &close).await, Handled::Done);
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["folded"]["place"] = json!(3)
    })
    .await;
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    assert_eq!(
        p.hub.stored().last().unwrap().decode().unwrap().env.kind,
        "note.assign"
    );

    let mut ambiguous = m.clone();
    ambiguous.place.seq = 3;
    ambiguous.env.id.push('y');
    ambiguous.body["names"] = json!(["complexity:complex", "complexity:simple", "risk:ordinary"]);
    assert_eq!(d.handle(&ctx, &ambiguous).await, Handled::Done);
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let journal = ctx
        .hub
        .doc_get("doc.coordinator.pool")
        .await
        .unwrap()
        .unwrap();
    let task = journal.value["open"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t[0]["issue"] == m.body["number"])
        .unwrap();
    assert!(task[1]["class"].is_null());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn taskless_turns_and_completions_need_no_about() {
    let (p, _, ctx, _) = setup().await;
    let mut turn = example("bridge/evt.bridge.turn.v2.examples/ok/started.json");
    turn["body"] = example("bridge/doc.bridge.seat.v2.examples/ok/control-distil-end.json")["turns"][0]["body"].clone();
    turn["env"]["role"] = json!("architect");
    turn["env"]["seat"] = json!("architect");
    let done = example("roles/evt.roles.done.v2.examples/ok/triaged.json");
    for (i, mut event) in [turn, done].into_iter().enumerate() {
        event["env"].as_object_mut().unwrap().remove("about");
        let m = Message::decode(
            &serde_json::to_vec(&event).unwrap(),
            Place::new("EVT", i as u64 + 1),
        )
        .unwrap();
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    }
    assert!(p.hub.stored().is_empty());
}

#[tokio::test]
async fn a_routing_sidecar_keeps_the_decision_identity_but_no_recipient() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let one = dispatch();
    let two = dispatch();
    let (a, b) = tokio::join!(one.handle(&ctx, &m), two.handle(&ctx, &m));
    assert!(a == Handled::Done || b == Handled::Done);
    let events: Vec<_> = p
        .hub
        .stored()
        .into_iter()
        .filter(|s| s.subject == "evt.coordinator.decision")
        .collect();
    assert_eq!(events.len(), 1);
    let decision = events[0].decode().unwrap();
    assert_eq!(
        decision.env.about.as_ref().unwrap().issue,
        m.body["number"].as_u64()
    );
    assert_eq!(decision.env.to, None);
    assert!(decision.body["to"].is_null());
    assert_eq!(
        p.hub
            .stored()
            .iter()
            .filter(|s| s.subject == format!("note.{PLAYED_SEAT}"))
            .count(),
        1
    );
    assert!(answering.findings().is_empty());
}
