//! `start_labels` in the rules says which tasks start by rule (#3612).
use super::room::label;
use super::*;

/// The task's labels beside its class, and rules that list these for hgl-ai.
async fn held_by(p: &Player, listed: Value) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["start_labels"] = listed;
    })
    .await;
}

fn with(m: &Message, names: &[&str]) -> Message {
    let mut m = m.clone();
    let own = m.body["names"].as_array_mut().unwrap();
    own.extend(names.iter().map(|n| json!(n)));
    m
}

pub(super) fn rules_changed(seq: u64) -> Message {
    let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("EVT", seq)).unwrap()
}

fn kinds(p: &Player) -> Vec<String> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.map(|m| m.env.kind).collect()
}

const STARTED: [&str; 3] = ["req.bridge.bind", "evt.coordinator.decision", "note.assign"];

#[tokio::test]
async fn only_a_task_with_a_listed_label_and_no_other_of_its_scope_starts() {
    let listed = json!({"hgl-ai":["unit:state","unit:rules","urgent"]});
    for (names, rules, starts) in [
        (&["unit:state"][..], &listed, true),
        (&["unit:state", "unit:rules"], &listed, true),
        (&["urgent"], &listed, true),
        // Another scope, and a label with none, say nothing.
        (&["unit:state", "area:docs", "bug"], &listed, true),
        (&["urgent", "unit:kit"], &listed, true),
        (&[], &listed, false),
        (&["unit:kit"], &listed, false),
        (&["unit:state", "unit:kit"], &listed, false),
        (&["unit:State"], &listed, false),
        (&["unit"], &listed, false),
        // A repository that is not in the map, and no map at all.
        (&["unit:kit"], &json!({"demo":["unit:state"]}), true),
        (&[], &json!({}), true),
    ] {
        let (mut p, unit, ctx, m) = setup().await;
        let answering = p.answer_requests(&unit).await;
        held_by(&p, rules.clone()).await;
        let m = with(&m, names);
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        let want: &[&str] = if starts { &STARTED } else { &[] };
        assert_eq!(kinds(&p), want, "{names:?} {rules}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_label_added_to_the_rules_starts_the_waiting_task() {
    let (mut p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    held_by(&p, json!({"hgl-ai":["unit:rules"]})).await;
    let m = with(&m, &["unit:state"]);
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    // Rules that still do not list it leave it where it is, unsaid.
    let changed = rules_changed(5);
    assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
    assert_eq!(kinds(&p), Vec::<String>::new());

    held_by(&p, json!({"hgl-ai":["unit:rules","unit:state"]})).await;
    let changed = rules_changed(6);
    assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
    assert_eq!(kinds(&p), STARTED);
    assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
    assert_eq!(kinds(&p), STARTED);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_held_task_takes_no_place_and_starts_when_its_labels_change() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    held_by(&p, json!({"hgl-ai":["unit:state"]})).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1);
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(kinds(&p), Vec::<String>::new());

    // The only place is still free for the next task.
    let next = label(&p, &m, 2, ("hgl-ai", 77)).await;
    let next = with(&next, &["unit:state"]);
    assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    assert_eq!(kinds(&p), STARTED);

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(2);
        // Either family can review, so N alone is short.
        let offers = r["mix"][0]["models"].clone();
        for row in r["mix"].as_array_mut().unwrap() {
            row["models"] = offers.clone();
        }
        r["dispatch_hold"]["holds"] = json!([]);
        for a in r["accounts"].as_object_mut().unwrap().values_mut() {
            a["workers"] = json!(9);
            a.as_object_mut().unwrap().remove("models");
        }
    })
    .await;
    let mut relabelled = with(&m, &["unit:state"]);
    relabelled.env.id.push('x');
    relabelled.place.seq = 3;
    fold(&p, &relabelled).await;
    assert_eq!(dispatch().handle(&ctx, &relabelled).await, Handled::Done);
    assert_eq!(kinds(&p), [STARTED, STARTED].concat());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_task_in_hand_keeps_its_worker_when_its_labels_no_longer_fit() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    held_by(&p, json!({"hgl-ai":["unit:state"]})).await;
    let started = with(&m, &["unit:state"]);
    assert_eq!(dispatch().handle(&ctx, &started).await, Handled::Done);
    let mut relabelled = m.clone();
    relabelled.env.id.push('x');
    relabelled.place.seq = 3;
    fold(&p, &relabelled).await;
    assert_eq!(dispatch().handle(&ctx, &relabelled).await, Handled::Done);
    held_by(&p, json!({"hgl-ai":["unit:rules"]})).await;
    assert_eq!(
        dispatch().handle(&ctx, &rules_changed(5)).await,
        Handled::Done
    );
    assert_eq!(kinds(&p), STARTED);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_start_labels_key_starts_only_its_repository_and_another_unit_routes_nothing() {
    let (mut p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    held_by(&p, json!({"hgl-ai":["unit:rules"]})).await;
    let m = with(&m, &["unit:state"]);
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    d.kept.take_judged();

    // Another unit's section routes and picks nothing.
    let mut other_unit = rules_changed(5);
    other_unit.env.id = "rules-builder".into();
    other_unit.body["keys"] = json!(["builder.test_slots"]);
    assert_eq!(d.handle(&ctx, &other_unit).await, Handled::Done);
    assert_eq!(d.kept.take_judged(), hgl_ai_coordinator::Judged::default());
    assert_eq!(kinds(&p), Vec::<String>::new());

    // Another repository's start_labels key touches nothing in hgl-ai.
    held_by(&p, json!({"hgl-ai":["unit:rules","unit:state"]})).await;
    let mut other_repo = rules_changed(6);
    other_repo.env.id = "rules-other-repo".into();
    other_repo.body["keys"] = json!(["start_labels.other"]);
    assert_eq!(d.handle(&ctx, &other_repo).await, Handled::Done);
    assert_eq!(d.kept.take_judged(), hgl_ai_coordinator::Judged::default());
    assert_eq!(kinds(&p), Vec::<String>::new());

    // The task's own repository key starts it without routing any review.
    let mut own_repo = rules_changed(7);
    own_repo.env.id = "rules-hgl-ai".into();
    own_repo.body["keys"] = json!(["start_labels.hgl-ai"]);
    assert_eq!(d.handle(&ctx, &own_repo).await, Handled::Done);
    let judged = d.kept.take_judged();
    assert_eq!((judged.planned, judged.routed), (0, 0));
    assert_eq!(kinds(&p), STARTED);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// A cut after saving `row.pending` (which clears `wants_room`) must still be
/// selected and finished on redelivery of the same narrow `start_labels.<repo>` event.
#[tokio::test]
async fn a_cut_during_a_narrow_start_labels_offer_finishes_on_redelivery() {
    let (mut p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    held_by(&p, json!({"hgl-ai":["unit:rules"]})).await;
    let m = with(&m, &["unit:state"]);
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);

    held_by(&p, json!({"hgl-ai":["unit:rules","unit:state"]})).await;
    let mut own_repo = rules_changed(7);
    own_repo.env.id = "rules-hgl-ai-cut".into();
    own_repo.body["keys"] = json!(["start_labels.hgl-ai"]);

    // Cut right before publishing the decision, after `admit` saved `pending`
    // and cleared `wants_room`.
    p.hub.cut("evt.coordinator.decision", 0);
    let cut = d.handle(&ctx, &own_repo).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    assert_eq!(kinds(&p), ["req.bridge.bind"]);

    // Redelivery on the same persistent `Dispatch` must still select the pending
    // task via `Waiters`, retry the bind, and complete admission once.
    assert_eq!(d.handle(&ctx, &own_repo).await, Handled::Done);
    assert_eq!(
        kinds(&p),
        [
            "req.bridge.bind",
            "req.bridge.bind",
            "evt.coordinator.decision",
            "note.assign",
        ]
    );
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn health_shows_the_labels_in_force() {
    let (p, _, ctx, _) = setup().await;
    for (rules, shown) in [
        (json!({}), "off: every task in the queue starts"),
        (
            json!({"demo":["go"],"hgl-ai":["unit:rules","unit:state"]}),
            "demo: go; hgl-ai: unit:rules, unit:state",
        ),
    ] {
        held_by(&p, rules).await;
        let checks = dispatch().checks(&ctx).await;
        let check = checks.iter().find(|c| c.name == "start-labels").unwrap();
        assert_eq!(check.detail, shown);
    }
}
