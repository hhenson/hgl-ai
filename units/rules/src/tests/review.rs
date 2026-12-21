use super::*;
use hgl_ai_kit::{Doc, Revision};
use runbook::revision_key;

fn dec14() -> Value {
    toml::from_str(include_str!("../../tests/fixtures/2026-12-14.toml")).unwrap()
}
fn dec19() -> Value {
    toml::from_str(include_str!("../../tests/fixtures/2026-12-19.toml")).unwrap()
}

#[tokio::test]
async fn only_owners_change_review_even_through_a_revert() {
    let (_, ctx) = fixture();
    let before = ok(&ctx, &controller(set("count", "tasks_in_hand", json!(2)))).await;
    let legacy = ctx.hub.doc_get(RULES).await.unwrap().unwrap();
    let event = ctx
        .hub
        .fetch(&format!("rules-rev-{}", legacy.revision))
        .await
        .unwrap();
    assert!(!proved(ctx.hub.as_ref(), &legacy, event.as_ref()).await);
    let add = set("add", "review", dec14());
    refuse_intact(&ctx, &controller(add.clone())).await;
    let first = ok(&ctx, &from("slack", add)).await;
    for m in [
        set("same", "review", dec14()),
        set("next", "review", dec19()),
        set("remove", "review", Value::Null),
        set("group", "review.reviewers.neon", json!({})),
        revert("back", &before["revision"]),
    ] {
        refuse_intact(&ctx, &controller(m)).await;
    }
    // A permissible edit and revert leave the policy in place.
    ok(&ctx, &controller(set("more", "tasks_in_hand", json!(3)))).await;
    ok(&ctx, &controller(revert("less", &first["revision"]))).await;
    assert_eq!(
        current(&ctx).await,
        json!({"tasks_in_hand":2,"review":dec14()})
    );

    // Reverting a count would also remove a named, empty selector.
    ok(&ctx, &controller(set("four", "tasks_in_hand", json!(4)))).await;
    ok(
        &ctx,
        &from("console", set("any", "review.reviewers.any", json!({}))),
    )
    .await;
    refuse_intact(&ctx, &controller(revert("both", &first["revision"]))).await;
    assert_eq!(current(&ctx).await["tasks_in_hand"], 4);
    ok(&ctx, &set("clear", "review", Value::Null)).await;
    refuse_intact(&ctx, &controller(revert("restore", &first["revision"]))).await;
    assert!(current(&ctx).await.get("review").is_none());
    ok(&ctx, &revert("restore", &first["revision"])).await;
    ok(&ctx, &revert("clear-again", &before["revision"])).await;
    assert!(current(&ctx).await.get("review").is_none());
}

// v2 validation_refuses_each_malformed_document, against JSON on both paths.
// An old archive can predate the strict decoder. Give it a valid event so
// the revert has to check the document itself.
#[tokio::test]
async fn malformed_review_is_refused_on_set_and_revert() {
    let (bus, ctx) = fixture();
    ok(&ctx, &set("valid", "review", dec19())).await;
    let h = ctx.hub.as_ref();
    let mut event = store::log(h).await.unwrap().remove(0);
    let mut bad = Vec::new();
    let valid = dec14();
    let rule = &valid["rule"][0];
    let path = &rule["path"][1];
    let stage = &path["stage"][0];
    for (at, field, value) in [
        ("", "bogus", json!(1)),
        ("", "reviewers", json!([])),
        ("/reviewers", "bad id", json!({})),
        ("/reviewers/neon", "tier", json!(1)),
        ("/reviewers/neon", "model", json!([])),
        ("/reviewers/neon", "model", json!(["é".repeat(65)])),
        ("/reviewers/neon", "model", json!(vec!["a"; 33])),
        ("/reviewers", "neon", json!([])),
        ("", "rule", json!([])),
        ("", "rule", json!([rule, rule])),
        ("", "rule", json!([["r"]])),
        ("/rule/0", "id", json!("bad id")),
        ("/rule/0", "note", json!(true)),
        ("/rule/0", "when", json!([])),
        ("/rule/0", "when", json!({"team":["x"]})),
        ("/rule/0", "when", json!({"class":[]})),
        ("/rule/0", "path", json!([])),
        ("/rule/0", "path", json!([path, path])),
        ("/rule/0", "path", json!([["p"]])),
        ("/rule/0/path/1", "weight", json!(1)),
        ("/rule/0/path/1", "stage", json!([])),
        ("/rule/0/path/1", "stage", json!([stage, stage])),
        ("/rule/0/path/1", "stage", json!([["a", ["key"], "any"]])),
    ] {
        let mut rows = valid.clone();
        rows.pointer_mut(at).unwrap()[field] = value;
        bad.push(rows);
    }
    for (field, value) in [
        ("colour", json!("red")),
        ("proof", json!([])),
        ("proof", json!(["trust"])),
        ("main", json!("anywhere")),
        ("carry", json!(["guess"])),
        ("reviewer", json!("nobody")),
        ("reviewer", json!([])),
        ("reviewer", Value::Null),
        ("reviewer", json!({"model":["x"], "tier":["x"]})),
        ("reviewer", json!({"model":[]})),
        ("family_not_in", json!(["owners"])),
        ("seat_not_in", json!(["signers"])),
        ("seat_not_in", json!(["stage:missing"])),
        ("after", json!(["first"])),
        ("after", json!(["final"])),
        ("family_not_in", json!(["stage:final"])),
    ] {
        let mut rows = valid.clone();
        rows["rule"][0]["path"][1]["stage"][0][field] = value;
        bad.push(rows);
    }
    for field in ["main", "proof"] {
        let mut rows = valid.clone();
        rows["rule"][0]["path"][1]["stage"][0]
            .as_object_mut()
            .unwrap()
            .remove(field);
        bad.push(rows);
    }
    for field in ["after", "seat_not_in", "family_not_in"] {
        let mut rows = valid.clone();
        let paths = &mut rows["rule"][0]["path"];
        paths[0]["stage"][0]["id"] = json!("elsewhere");
        paths[1]["stage"][1][field] = if field == "after" {
            json!(["elsewhere"])
        } else {
            json!(["stage:elsewhere"])
        };
        bad.push(rows);
    }
    for (i, rows) in bad.into_iter().enumerate() {
        refuse(&ctx, &set(&format!("set-{i}"), "review", rows.clone())).await;
        let n = 1000 + i as u64;
        event["revision"] = json!(n);
        h.doc_create(
            &revision_key(n),
            json!({"event":event,"document":{"review":rows}}),
        )
        .await
        .unwrap();
        assert!(store::at(h, n).await.is_ok());
        refuse(&ctx, &revert(&format!("undo-{i}"), &json!(n))).await;
    }
    // Editing just one group must still check every reference.
    refuse(&ctx, &set("drop", "review.reviewers.carbon", Value::Null)).await;
    assert_eq!(current(&ctx).await["review"], dec19());
    assert_eq!(bus.stored().len(), 1);
    assert_eq!(bus.writes().iter().filter(|w| w.name == RULES).count(), 1);
}

// Model #2410 and #2658 using only the public event and doc.rules.v2.
// An unarchived write has no publication, even though doc_get_at can see it.
async fn proved(h: &dyn Hub, current: &Doc, event: Option<&Message>) -> bool {
    let Some(event) = event else { return false };
    let n = current.revision;
    if n == Revision(0)
        || event.env.sender != "rules"
        || event.env.kind != "evt.rules.changed"
        || event.env.v != 1
        || !schema::accepts("evt.rules.changed.v1", &event.body)
        || event.body["revision"] != n.0
        || current.value.get("review").is_none()
        || validate::typed(&current.value).is_err()
    {
        return false;
    }
    h.doc_get_at(RULES, n)
        .await
        .unwrap()
        .is_some_and(|kept| kept.revision == n && kept.value == current.value)
}

#[tokio::test]
async fn review_publication_waits_for_the_archive_and_replays_once() {
    let (bus, ctx) = fixture();
    let reader = bus.connect("lander");
    let mut edit = set("policy", "review", dec14());
    edit.body["thread"] = json!("q-1234abcd");
    bus.cut(&revision_key(2), 0);
    assert_eq!(Rules.request(&ctx, &edit).await.state, State::Refused);
    let doc = reader.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(doc.revision, Revision(2));
    assert_eq!(doc.value["review"], dec14());
    assert!(store::at(ctx.hub.as_ref(), 2).await.is_err());
    assert!(bus.stored().is_empty());
    assert!(
        !proved(
            &reader,
            &doc,
            reader.fetch("rules-rev-2").await.unwrap().as_ref()
        )
        .await
    );

    let restarted = context(&bus);
    store::apply(restarted.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let replay = Rules.request(&restarted, &edit).await;
    assert!(replay.repeated);
    assert_eq!(replay.value.unwrap()["revision"], 2);
    assert_eq!(reader.doc_get(RULES).await.unwrap().unwrap(), doc);
    let event = reader.fetch("rules-rev-2").await.unwrap().unwrap();
    assert!(proved(&reader, &doc, Some(&event)).await);
    let archived = restarted
        .hub
        .doc_get(&revision_key(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        archived.value,
        json!({"document":doc.value,"event":event.body})
    );
    assert_eq!(event.body["thread"], edit.body["thread"]);
    assert_eq!(bus.stored().len(), 1);
    assert_eq!(bus.writes().iter().filter(|w| w.name == RULES).count(), 1);

    let mut different = doc.clone();
    different.value["review"] = dec19();
    assert!(!proved(&reader, &different, Some(&event)).await);
    different.value = json!({});
    assert!(!proved(&reader, &different, Some(&event)).await);
    let next = ok(&restarted, &set("update", "review", dec19())).await;
    let now = reader.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(next["revision"], now.revision.0);
    assert!(!proved(&reader, &now, Some(&event)).await);
    let new_event = reader
        .fetch(&format!("rules-rev-{}", now.revision))
        .await
        .unwrap()
        .unwrap();
    assert!(proved(&reader, &now, Some(&new_event)).await);
    assert_eq!(
        store::at(restarted.hub.as_ref(), 2).await.unwrap(),
        doc.value
    );
    restarted.hub.doc_delete(RULES, now.revision).await.unwrap();
    assert!(!proved(&reader, &now, Some(&new_event)).await);
}

#[tokio::test]
async fn review_history_must_agree_with_its_key_and_bucket_value() {
    for defect in ["missing", "revision", "document"] {
        let (_, ctx) = fixture();
        let h = ctx.hub.as_ref();
        let first = ok(&ctx, &set("first", "review", dec14())).await;
        ok(&ctx, &set("second", "review", dec19())).await;
        let n = first["revision"].as_u64().unwrap();
        let key = revision_key(n);
        let mut archive = h.doc_get(&key).await.unwrap().unwrap();
        if defect == "missing" {
            h.doc_delete(&key, archive.revision).await.unwrap();
        } else {
            if defect == "revision" {
                archive.value["event"]["revision"] = json!(n + 1);
            } else {
                archive.value["document"]["review"] = dec19();
            }
            h.doc_update(&key, archive.value, archive.revision)
                .await
                .unwrap();
        }
        assert!(store::at(h, n).await.is_err());
        refuse(&ctx, &revert("bad", &first["revision"])).await;
        assert_eq!(current(&ctx).await["review"], dec19());
    }
}
