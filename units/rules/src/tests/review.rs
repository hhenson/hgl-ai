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
    assert!(!proved(ctx.hub.as_ref(), &legacy).await);
    refuse_intact(&ctx, &controller(set("add", "review", dec14()))).await;
    let first = ok(&ctx, &tapped(set("add-with-tap", "review", dec14()))).await;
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
    ok(&ctx, &tapped(set("any", "review.reviewers.any", json!({})))).await;
    refuse_intact(&ctx, &controller(revert("both", &first["revision"]))).await;
    assert_eq!(current(&ctx).await["tasks_in_hand"], 4);
    ok(&ctx, &set("clear", "review", Value::Null)).await;
    refuse_intact(&ctx, &controller(revert("restore", &first["revision"]))).await;
    assert!(current(&ctx).await.get("review").is_none());
    ok(&ctx, &revert("owner-restore", &first["revision"])).await;
    ok(&ctx, &revert("clear-again", &before["revision"])).await;
    assert!(current(&ctx).await.get("review").is_none());
}

// v2 validation_refuses_each_malformed_document, against JSON on both paths.
// Seed a damaged archive with valid metadata so the revert has to check
// the document itself.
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
        ("/rule/0/path/1", "train_main", json!("stacked")),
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
        ("writer_family_counts", json!("yes")),
        ("writer_family_counts", Value::Null),
        ("proof", json!([])),
        ("proof", json!(["trust"])),
        ("main", json!("anywhere")),
        ("main", json!("stacked")),
        ("train_main", json!("stack")),
        ("train_main", Value::Null),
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
    // Even a valid train choice cannot supply the required main.
    let mut rows = valid.clone();
    let stage = &mut rows["rule"][0]["path"][1]["stage"][0];
    stage["train_main"] = json!("stacked");
    stage.as_object_mut().unwrap().remove("main");
    bad.push(rows);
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
        event["line"] = json!(format!(
            "20261218T000000Z rules set review (revision {n}): adjust"
        ));
        h.doc_create(
            &revision_key(n),
            json!({"event":event,"document":{"review":rows},"review_checked":true,
                "verb":"set","request":"valid"}),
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

// Model #2410 and #2658 comparing a snapshot to the public, checked read.
async fn proved(h: &dyn Hub, current: &Doc) -> bool {
    let result = command::run(h, &["rules".into(), "show".into()], None).await;
    current.revision.0 > 0
        && current.value.get("review").is_some()
        && result.is_ok_and(|out| {
            out.value["revision"] == current.revision.0 && out.value["document"] == current.value
        })
}

#[tokio::test]
async fn review_publication_waits_for_the_archive_and_replays_once() {
    let (bus, ctx) = fixture();
    let reader = bus.connect("lander");
    let mut edit = set("policy", "review", dec14());
    edit.body["thread"] = json!("q-1234abcd");
    bus.cut(&revision_key(2), 0);
    // The service stops while it waits to try again.
    assert!(Rules.request(&ctx, &edit).now_or_never().is_none());
    let doc = reader.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(doc.revision, Revision(2));
    assert_eq!(doc.value["review"], dec14());
    assert!(store::at(ctx.hub.as_ref(), 2).await.is_err());
    assert!(bus.stored().is_empty());
    assert!(!proved(&reader, &doc).await);

    let restarted = context(&bus);
    store::apply(restarted.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let replay = Rules.request(&restarted, &edit).await;
    assert!(replay.repeated);
    assert_eq!(replay.value.unwrap()["revision"], 2);
    assert_eq!(reader.doc_get(RULES).await.unwrap().unwrap(), doc);
    let event = reader.fetch("rules-rev-2").await.unwrap().unwrap();
    assert!(proved(&reader, &doc).await);
    let archived = restarted
        .hub
        .doc_get(&revision_key(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        archived.value,
        json!({"document":doc.value,"event":event.body,"review_checked":true,
            "verb":"set","request":"policy"})
    );
    assert_eq!(event.body["thread"], edit.body["thread"]);
    assert_eq!(bus.stored().len(), 1);
    assert_eq!(bus.writes().iter().filter(|w| w.name == RULES).count(), 1);

    let mut different = doc.clone();
    different.value["review"] = dec19();
    assert!(!proved(&reader, &different).await);
    different.value = json!({});
    assert!(!proved(&reader, &different).await);
    let next = ok(&restarted, &set("update", "review", dec19())).await;
    let now = reader.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(next["revision"], now.revision.0);
    assert!(!proved(&reader, &doc).await);
    assert!(proved(&reader, &now).await);
    assert_eq!(
        store::at(restarted.hub.as_ref(), 2).await.unwrap(),
        doc.value
    );
    restarted.hub.doc_delete(RULES, now.revision).await.unwrap();
    assert!(!proved(&reader, &now).await);
}

fn train_by_risk() -> Value {
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/rules/doc.rules.v2.examples/ok/review-train-by-risk.json"
    ))
    .unwrap();
    example["review"].clone()
}

#[tokio::test]
async fn train_choice_switches_and_reverts_only_with_owner_authority() {
    use crate::review_policy::{MainNeed, Policy, TrainMain};

    let (_, ctx) = fixture();
    let rows = train_by_risk();
    let old = ok(&ctx, &set("prior", "review", dec19())).await;
    refuse_intact(&ctx, &controller(set("denied", "review", rows.clone()))).await;
    let selected = ok(&ctx, &tapped(set("select", "review", rows.clone()))).await;
    let saved = current(&ctx).await;
    assert_eq!(saved["review"], rows);

    // Coordinator and Lander evaluate the selectors. Only an explicit
    // ordinary risk can match the stacked row in this policy.
    let rules = serde_json::from_value::<Policy>(saved["review"].clone())
        .unwrap()
        .rule;
    assert_eq!(rules.len(), 2);
    for (row, risk, choice) in [
        (&rules[0], "ordinary", TrainMain::Stacked),
        (&rules[1], "sensitive", TrainMain::Disjoint),
    ] {
        assert_eq!(row.when.risk.as_deref().unwrap(), [risk]);
        let stage = &row.path[0].stage[0];
        assert_eq!(stage.main, MainNeed::Current);
        assert_eq!(stage.train_main, Some(choice));
    }

    let mut switched = rows.clone();
    for choice in ["any", "current"] {
        switched["rule"][0]["path"][0]["stage"][0]["train_main"] = json!(choice);
        let reply = ok(&ctx, &set(choice, "review", switched.clone())).await;
        assert_eq!(reply["state"], "changed");
        assert_eq!(current(&ctx).await["review"], switched);
    }
    // Only train_main differs.
    refuse_intact(&ctx, &controller(revert("blocked", &selected["revision"]))).await;
    let restored = ok(&ctx, &revert("restore", &selected["revision"])).await;
    assert_eq!(current(&ctx).await["review"], rows);
    let event = store::log(ctx.hub.as_ref()).await.unwrap().pop().unwrap();
    assert_eq!(event["revision"], restored["revision"]);
    assert_eq!(event["reverted_to"], selected["revision"]);
    assert_eq!(event["keys"], json!(["review"]));
    ok(&ctx, &tapped(revert("prior-rows", &old["revision"]))).await;
    assert_eq!(current(&ctx).await["review"], dec19());
}

#[tokio::test]
async fn unrelated_edit_keeps_review_and_its_evidence_across_restart() {
    check_review_restart(dec19()).await;
    check_review_restart(train_by_risk()).await;
}

async fn check_review_restart(rows: Value) {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let set_reply = ok(&ctx, &set("policy", "review", rows.clone())).await;
    let first = revision_key(set_reply["revision"].as_u64().unwrap());
    let original = h.doc_get(&first).await.unwrap().unwrap();
    assert_eq!(original.value["document"], json!({"review":rows}));

    // Stop after the unrelated edit is archived but before its event is published.
    let edit = controller(set("count", "tasks_in_hand", json!(4)));
    bus.cut("evt.rules.changed", 0);
    assert!(Rules.request(&ctx, &edit).now_or_never().is_none());
    let doc = h.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(doc.value, json!({"review":rows,"tasks_in_hand":4}));
    let n = doc.revision.0;
    let key = revision_key(n);
    let archive = h.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(bus.stored().len(), 1);

    let restarted = context(&bus);
    let reader = bus.connect("coordinator");
    store::apply(restarted.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let replay = Rules.request(&restarted, &edit).await;
    assert!(replay.repeated);
    assert_eq!(
        replay.value.unwrap(),
        json!({"state":"changed","revision":n})
    );
    assert!(proved(&reader, &doc).await);
    assert_eq!(h.doc_get(&first).await.unwrap().unwrap(), original);
    assert_eq!(h.doc_get(&key).await.unwrap().unwrap(), archive);
    let event = reader
        .fetch(&format!("rules-rev-{n}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.body["keys"], json!(["tasks_in_hand"]));
    assert_eq!(event.body["by"], "control");
    assert_eq!(event.body["reason"], "adjust");
    assert_eq!(
        archive.value,
        json!({"document":doc.value,"event":event.body,"review_checked":true,
            "verb":"set","request":"count"})
    );
    assert_eq!(bus.stored().len(), 2);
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

#[tokio::test]
async fn public_read_requires_attribution_and_a_consistent_decision_line() {
    let (bus, ctx) = fixture();
    ok(&ctx, &set("first", "review", dec14())).await;
    ok(&ctx, &set("second", "review", dec19())).await;
    let reader = bus.connect("lander");
    let doc = reader.doc_get(RULES).await.unwrap().unwrap();
    assert!(proved(&reader, &doc).await);
    let h = ctx.hub.as_ref();
    let key = revision_key(doc.revision.0);
    let archive = h.doc_get(&key).await.unwrap().unwrap();
    // Same stamp, verb, key and reason. Only the revision differs.
    let previous = store::log(h).await.unwrap().remove(0);
    let mut revision = archive.revision;
    for field in ["by", "line", "verb", "blank", "reason", "keys"] {
        let mut damaged = archive.value.clone();
        let event = &mut damaged["event"];
        match field {
            "by" => {
                event.as_object_mut().unwrap().remove("by");
            }
            "line" => event["line"] = previous["line"].clone(),
            "verb" => {
                event["line"] = json!(
                    event["line"]
                        .as_str()
                        .unwrap()
                        .replace("rules set ", "rules unset ")
                )
            }
            "blank" => event["by"] = json!(" "),
            "reason" => event["reason"] = json!("different"),
            _ => event["keys"] = json!(["tasks_in_hand"]),
        }
        assert!(schema::accepts("evt.rules.changed.v1", event));
        revision = h.doc_update(&key, damaged, revision).await.unwrap();
        assert!(!proved(&reader, &doc).await, "{field}");
        assert!(store::at(h, doc.revision.0).await.is_err());
    }
}

#[tokio::test]
async fn checked_history_distinguishes_unset_requested_revert_and_recovery() {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let reader = bus.connect("lander");
    let first = ok(&ctx, &set("policy", "review", dec14())).await;
    ok(&ctx, &controller(set("count", "tasks_in_hand", json!(4)))).await;
    ok(
        &ctx,
        &controller(set("unset", "tasks_in_hand", Value::Null)),
    )
    .await;
    let unset = reader.doc_get(RULES).await.unwrap().unwrap();
    assert!(proved(&reader, &unset).await);
    assert!(unset.value.get("tasks_in_hand").is_none());
    assert_eq!(
        store::log(h).await.unwrap().last().unwrap()["request"],
        "unset"
    );

    recover_latest(&ctx).await;
    let recovered = reader.doc_get(RULES).await.unwrap().unwrap();
    assert!(proved(&reader, &recovered).await);
    let automatic = store::log(h).await.unwrap().pop().unwrap();
    assert!(automatic.get("request").is_none());
    assert_eq!(automatic["reverted_to"], unset.revision.0);

    ok(&ctx, &controller(set("again", "tasks_in_hand", json!(5)))).await;
    // Matching the automatic author's text cannot turn a requested revert
    // into recovery if the event loses its request id.
    let mut undo = revert("undo", &first["revision"]);
    undo.body["by"] = automatic["by"].clone();
    undo.body["reason"] = automatic["reason"].clone();
    ok(&ctx, &undo).await;
    let reverted = reader.doc_get(RULES).await.unwrap().unwrap();
    assert!(proved(&reader, &reverted).await);
    let key = revision_key(reverted.revision.0);
    let mut archive = h.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(
        archive.value["event"]
            .as_object_mut()
            .unwrap()
            .remove("request"),
        Some(json!("undo"))
    );
    h.doc_update(&key, archive.value, archive.revision)
        .await
        .unwrap();
    assert!(!proved(&reader, &reverted).await);
}

#[tokio::test]
async fn settled_legacy_review_requires_a_fresh_whole_policy_owner_write() {
    for replacement in [dec19(), dec14(), Value::Null] {
        let (bus, ctx) = fixture();
        let h = ctx.hub.as_ref();
        let reader = bus.connect("coordinator");
        let initial =
            json!({"tasks_in_hand":3,"review":dec14(),"dispatch_hold":fleet()["dispatch_hold"]});
        let n = h.doc_create(RULES, initial.clone()).await.unwrap();
        let archive = json!({"document":initial,"event":{
            "revision":n,"request":"old","by":"op","reason":"adjust","keys":["review"],
            "stamp":"20261218T000000Z","line":format!("20261218T000000Z rules set review (revision {n}): adjust")
        }});
        let key = revision_key(n.0);
        h.doc_create(&key, archive.clone()).await.unwrap();
        h.doc_create("doc.rules.journal", json!({"current":n}))
            .await
            .unwrap();
        store::apply(h, store::Input::Initialize).await.unwrap();
        let before = reader.doc_get(RULES).await.unwrap().unwrap();
        assert_eq!(before.revision, n);
        assert!(!proved(&reader, &before).await);
        // The hold is still active at the first tick. An actual expiry
        // must wait for repair instead of certifying the legacy rows.
        let due = hgl_ai_kit::clock::parse_stamp("20261218T180000Z").unwrap();
        store::expire(h, due - chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert!(store::expire(h, due).await.is_err());
        assert_eq!(reader.doc_get(RULES).await.unwrap().unwrap(), before);
        assert!(!proved(&reader, &before).await);
        refuse(&ctx, &controller(set("remove", "review", Value::Null))).await;
        refuse(&ctx, &controller(set("count", "tasks_in_hand", json!(5)))).await;
        refuse(&ctx, &set("unrelated", "tasks_in_hand", json!(5))).await;
        refuse(&ctx, &set("partial", "review.reviewers.any", json!({}))).await;
        refuse(&ctx, &set("bad", "review", json!({"rule":[]}))).await;
        let mut stale = set("stale", "review", replacement.clone());
        stale.body["if_revision"] = json!(0);
        assert_eq!(ok(&ctx, &stale).await["state"], "stale");
        assert_eq!(reader.doc_get(RULES).await.unwrap().unwrap(), before);
        let repair = tapped(set("repair", "review", replacement.clone()));
        let reply = ok(&ctx, &repair).await;
        assert_eq!(reply["state"], "changed");
        let now = reader.doc_get(RULES).await.unwrap().unwrap();
        assert!(now.revision > n);
        assert_eq!(now.value["tasks_in_hand"], 3);
        assert_eq!(
            now.value.get("review"),
            (!replacement.is_null()).then_some(&replacement)
        );
        assert_eq!(proved(&reader, &now).await, !replacement.is_null());
        assert!(store::at(h, n.0).await.is_err());
        assert_eq!(h.doc_get(&key).await.unwrap().unwrap().value, archive);
        assert!(Rules.request(&ctx, &repair).await.repeated);
        assert_eq!(bus.stored().len(), 1);
        store::expire(h, due).await.unwrap();
        assert_eq!(
            current(&ctx).await["dispatch_hold"]["holds"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn current_review_needs_an_independent_checked_archive_even_with_a_live_event() {
    for defect in ["missing", "revision", "document", "legacy"] {
        let (bus, ctx) = fixture();
        ok(&ctx, &set("policy", "review", dec14())).await;
        let reader = bus.connect("coordinator");
        let doc = reader.doc_get(RULES).await.unwrap().unwrap();
        assert!(proved(&reader, &doc).await);
        let key = revision_key(doc.revision.0);
        let h = ctx.hub.as_ref();
        let mut archive = h.doc_get(&key).await.unwrap().unwrap();
        match defect {
            "missing" => h.doc_delete(&key, archive.revision).await.unwrap(),
            _ => {
                match defect {
                    "revision" => archive.value["event"]["revision"] = json!(99),
                    "document" => archive.value["document"]["review"] = dec19(),
                    _ => {
                        archive
                            .value
                            .as_object_mut()
                            .unwrap()
                            .remove("review_checked");
                    }
                }
                h.doc_update(&key, archive.value, archive.revision)
                    .await
                    .unwrap();
            }
        }
        assert!(reader.fetch("rules-rev-2").await.unwrap().is_some());
        assert_eq!(
            reader.doc_get_at(RULES, doc.revision).await.unwrap(),
            Some(doc.clone())
        );
        assert!(!proved(&reader, &doc).await, "{defect}");
        assert!(store::apply(h, store::Input::Initialize).await.is_err());
    }
}

// Recreate an outstanding plan from the previous writer. Its human-readable
// by and fingerprint cannot establish an authenticated owner channel.
#[tokio::test]
async fn upgrade_fences_unchecked_review_plans_on_both_sides_of_the_write() {
    for written in [false, true] {
        for change in [
            "add",
            "invalid",
            "damaged",
            "replace",
            "remove",
            "unrelated",
        ] {
            let (bus, ctx) = fixture();
            let h = ctx.hub.as_ref();
            if matches!(change, "replace" | "remove") {
                ok(&ctx, &set("initial", "review", dec14())).await;
            } else {
                ok(&ctx, &set("initial", "tasks_in_hand", json!(1))).await;
            }
            let base = h.doc_get(RULES).await.unwrap().unwrap();
            let request = match change {
                "invalid" | "damaged" => set("pending", "review", json!({"rule":[]})),
                "remove" => set("pending", "review", Value::Null),
                "unrelated" => set("pending", "tasks_in_hand", json!(2)),
                _ => set("pending", "review", dec19()),
            };
            let (document, mut event) =
                edit::plan(&base.value, &controller(request), None).unwrap();
            event["by"] = json!("owner");
            event["stamp"] = json!("20261218T000000Z");
            let mut plan = json!({
                "base":base.revision,"document":document,"event":event,"fingerprint":"old"
            });
            // Even a plan from a checked writer must still validate at restart.
            if change == "damaged" {
                plan["review_checked"] = json!(true);
            }
            let journal = h.doc_get("doc.rules.journal").await.unwrap().unwrap();
            h.doc_update("doc.rules.journal", json!({"plan":plan}), journal.revision)
                .await
                .unwrap();
            if written {
                h.doc_update(RULES, document, base.revision).await.unwrap();
            }
            let before = h.doc_get(RULES).await.unwrap().unwrap();
            let writes = bus.writes().len();
            let restarted = bus.connect("rules");
            let result = store::apply(&restarted, store::Input::Initialize).await;
            if change == "unrelated" {
                result.unwrap();
                assert_eq!(current(&ctx).await["tasks_in_hand"], 2);
                assert_eq!(bus.stored().len(), 2);
                continue;
            }
            assert!(result.is_err(), "{change}, written={written}");
            assert_eq!(bus.writes().len(), writes);
            assert_eq!(bus.stored().len(), 1);
            assert_eq!(h.doc_get(RULES).await.unwrap().unwrap(), before);
            assert!(
                h.doc_get(&store::receipt("pending"))
                    .await
                    .unwrap()
                    .is_none()
            );
            if written {
                assert!(!proved(&bus.connect("lander"), &before).await);
            }
        }
    }
}

/// #3470: a stage says whether a reviewer of the writer's family counts.
#[tokio::test]
async fn the_owner_sets_whether_the_writers_family_counts_and_it_is_kept_as_written() {
    let (_, ctx) = fixture();
    let example = serde_json::from_str::<Value>(include_str!(
        "../../../../contracts/rules/doc.rules.v2.examples/ok/review-writer-family-counts.json"
    ))
    .unwrap();
    let on = example["review"].clone();
    let at = "/rule/0/path/0/stage/0/writer_family_counts";
    assert_eq!(on.pointer(at), Some(&json!(true)));
    refuse_intact(&ctx, &controller(set("not-owner", "review", on.clone()))).await;
    ok(&ctx, &set("on", "review", on.clone())).await;
    assert_eq!(current(&ctx).await["review"], on);
    // A bad value keeps the last good one.
    let mut bad = on.clone();
    *bad.pointer_mut(at).unwrap() = json!("no");
    refuse(&ctx, &set("bad", "review", bad)).await;
    let mut off = on.clone();
    *off.pointer_mut(at).unwrap() = json!(false);
    ok(&ctx, &set("off", "review", off.clone())).await;
    assert_eq!(current(&ctx).await["review"], off);
}

#[tokio::test]
async fn a_claimed_legacy_conflict_recovers_and_stays_readable() {
    let (_, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let base = ok(&ctx, &set("budget", "rules.attempts", json!(1))).await;
    let document = json!({
        "review": dec14(),
        "rules": {"attempts": 1, "future_field": 2},
        "scheduler": {"lease_ttl": 30, "lease_refresh_every": 30}
    });
    let event = json!({
        "by":"operator","reason":"legacy edit","keys":["review","scheduler"],
        "stamp":"20261218T000000Z","verb":"set","request":"legacy-edit"
    });
    let journal = h.doc_get("doc.rules.journal").await.unwrap().unwrap();
    h.doc_update(
        "doc.rules.journal",
        json!({"plan":{
            "base":base["revision"],"document":document,"event":event,
            "fingerprint":"","review_checked":true
        }}),
        journal.revision,
    )
    .await
    .unwrap();
    store::apply(h, store::Input::HeadChanged).await.unwrap();
    let recovered = h.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(recovered.value, document);

    ok(&ctx, &set("unrelated", "tasks_in_hand", json!(2))).await;
    let args = [
        "rules".into(),
        "diff".into(),
        recovered.revision.0.to_string(),
    ];
    command::run(h, &args, None).await.unwrap();
    refuse(
        &ctx,
        &set(
            "another-conflict",
            "scheduler.lease_refresh_every",
            json!(31),
        ),
    )
    .await;
    ok(
        &ctx,
        &set("corrected", "scheduler.lease_refresh_every", json!(29)),
    )
    .await;
}
