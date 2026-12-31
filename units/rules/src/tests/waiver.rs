use super::*;
use chrono::Duration;

fn stored() -> Value {
    serde_json::from_str(include_str!(
        "../../../../contracts/rules/doc.rules.v2.examples/ok/waiver.json"
    ))
    .unwrap()
}

#[tokio::test]
async fn refuses_waiver_without_a_supported_reader_or_valid_end() {
    let (_, ctx) = fixture();
    let mut waiver = stored()["waivers"]["restore"].clone();
    waiver.as_object_mut().unwrap().remove("set");
    for (i, (until, reason)) in [
        (None, "can honor waiver of reviewed"),
        (Some("20261232T000000Z"), "must be a UTC expiry"),
        (Some("20261218T000000Z"), "must be in the future"),
        (Some("20261225T000000Z"), "can honor waiver of reviewed"),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(until) = until {
            waiver["until"] = json!(until);
        } else {
            waiver.as_object_mut().unwrap().remove("until");
        }
        let req = set(&format!("waiver-{i}"), "waivers.restore", waiver.clone());
        let reply = Rules.request(&ctx, &req).await;
        assert_eq!(reply.state, State::Refused);
        assert!(reply.reason.unwrap().contains(reason));
        assert!(ctx.hub.doc_get(RULES).await.unwrap().is_none());
    }
    refuse(
        &ctx,
        &controller(set("controller", "waivers.restore", waiver)),
    )
    .await;
}

#[tokio::test]
async fn a_supported_set_records_the_expiry_attribution_and_consequence() {
    let (_, ctx) = fixture();
    let mut waiver = stored()["waivers"]["restore"].clone();
    // The published example carries another date and attribution.
    waiver.as_object_mut().unwrap().remove("until");
    for (id, until) in [
        ("default-end", "20261219T000000Z"),
        ("explicit-end", "20261225T000000Z"),
    ] {
        if id == "explicit-end" {
            waiver["until"] = json!(until);
        }
        let req = set(id, "waivers.restore", waiver.clone());
        let reply = store::apply_with_waiver_readers(
            ctx.hub.as_ref(),
            store::Input::Request(&req),
            &["reviewed"],
        )
        .await
        .unwrap();
        assert_eq!(reply.state, State::Done);
        let reply = reply.value.unwrap();
        assert_eq!(reply["state"], "changed");
        assert_eq!(
            reply["warnings"],
            json!([format!(
                "waiver restore leaves out reviewed for demo#691 at {} until {until}",
                waiver["head"].as_str().unwrap()
            )])
        );
        let doc = current(&ctx).await;
        let kept = &doc["waivers"]["restore"];
        assert_eq!(kept["until"], until);
        assert_eq!(kept["set"]["at"], "20261218T000000Z");
        assert_eq!(kept["set"]["by"], "op");
        assert_eq!(kept["set"]["reason"], "adjust");
    }
}

#[tokio::test]
async fn expiry_is_visible_at_the_deadline_and_pruned_on_the_next_write() {
    let (hub, clock) = MemoryHub::scripted();
    let ctx = context(&hub);
    clock.set("2026-12-30T11:59:59Z".parse().unwrap());
    ctx.hub.doc_create(RULES, stored()).await.unwrap();

    let show = ["rules", "show"].map(String::from);
    let before = command::run(ctx.hub.as_ref(), &show, None).await.unwrap();
    assert!(before.value.get("warnings").is_none());
    clock.advance(Duration::seconds(1));
    let expired = command::run(ctx.hub.as_ref(), &show, None).await.unwrap();
    assert!(
        expired
            .text
            .contains("expired and no longer waives reviewed for demo#691")
    );
    assert_eq!(current(&ctx).await, stored());

    let reply = ok(
        &ctx,
        &controller(set("unrelated", "tasks_in_hand", json!(3))),
    )
    .await;
    assert_eq!(current(&ctx).await, json!({"tasks_in_hand":3}));
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(log[0]["revision"], reply["revision"]);
    assert_eq!(log[0]["keys"], json!(["tasks_in_hand", "waivers"]));
    let cleared = command::run(ctx.hub.as_ref(), &show, None).await.unwrap();
    assert!(cleared.value.get("warnings").is_none());
}

#[tokio::test]
async fn no_waivers_or_flow_keeps_an_ordinary_edit_and_show() {
    let (_, ctx) = fixture();
    let reply = ok(&ctx, &set("ordinary", "tasks_in_hand", json!(2))).await;
    assert!(reply.get("warnings").is_none());
    let show = ["rules", "show"].map(String::from);
    let shown = command::run(ctx.hub.as_ref(), &show, None).await.unwrap();
    assert_eq!(
        shown.value,
        json!({"revision":reply["revision"],"document":{"tasks_in_hand":2}})
    );
}

#[tokio::test]
async fn head_cleanup_works_on_either_side_of_state_folding() {
    for (state_first, stale_link, legacy) in [
        (false, false, ""),
        (false, false, "late-link"),
        (true, false, ""),
        (true, true, ""),
        (true, true, "corrected"),
        (true, true, "same-second"),
        (true, false, "same-pr-second"),
        (true, true, "replacement-open"),
        (true, false, "push"),
        (true, false, "open"),
        (true, false, "unrelated"),
        (true, false, "supplement"),
    ] {
        let (hub, clock) = MemoryHub::scripted();
        let ctx = context(&hub);
        let state = hub.connect("state");
        let forge = hub.connect("forge");
        let push = |id: &str, n, pr, head: String| {
            Draft::new(
                "evt.forge.pr",
                json!({"kind":"pull-request-synchronized","push":n}),
            )
            .id(id)
            .about(hgl_ai_kit::hub::About {
                repo: Some("demo".into()),
                issue: if legacy == "replacement-open" && pr == 12
                    || matches!(id, "untagged" | "replayed")
                {
                    None
                } else if legacy == "unrelated" && pr == 13
                    || matches!(id, "supplement" | "other-1" | "other-2" | "corrected")
                {
                    Some(692)
                } else {
                    Some(691)
                },
                pr: Some(pr),
                head: Some(head),
                ..Default::default()
            })
        };
        clock.set("2026-12-29T11:59:59Z".parse().unwrap());
        let waived_head = stored()["waivers"]["restore"]["head"]
            .as_str()
            .unwrap()
            .to_owned();
        let older_head = waived_head.clone();
        let older = forge
            .publish(push("older", 1, 12, older_head.clone()))
            .await
            .unwrap();
        let older = forge.read_at(&older.place).await.unwrap().unwrap();
        let replacement = if stale_link || legacy == "unrelated" {
            let event = forge
                .publish(push("replacement", 1, 13, waived_head.clone()))
                .await
                .unwrap();
            forge.read_at(&event.place).await.unwrap()
        } else {
            None
        };
        clock.advance(Duration::seconds(
            if matches!(legacy, "same-second" | "same-pr-second") {
                1
            } else {
                2
            },
        ));
        ctx.hub.doc_create(RULES, stored()).await.unwrap();
        if legacy == "push" {
            ctx.hub
                .doc_create(
                    "doc.rules.waiver-push.demo.12",
                    json!({"push":1,"head":older_head,"at":"20261229T115959Z"}),
                )
                .await
                .unwrap();
        } else if legacy == "open" {
            let key = format!("doc.rules.waiver-head.demo.12.{waived_head}");
            ctx.hub
                .doc_create(&key, json!({"at":"20261229T115959Z"}))
                .await
                .unwrap();
        } else {
            assert_eq!(Rules.handle(&ctx, &older).await, Handled::Done);
        }
        if legacy == "replacement-open" {
            let key = format!("doc.rules.waiver-head.demo.13.{waived_head}");
            ctx.hub
                .doc_create(&key, json!({"at":"20261229T120000Z"}))
                .await
                .unwrap();
        } else if let Some(replacement) = replacement {
            assert_eq!(Rules.handle(&ctx, &replacement).await, Handled::Done);
            // Simulate a PR-only marker newer than the explicit replacement
            // binding, as an older writer could leave behind.
            if stale_link {
                let key = format!("doc.rules.waiver-head.demo.12.{waived_head}");
                ctx.hub
                    .doc_create(&key, json!({"at":"20261229T120000Z"}))
                    .await
                    .unwrap();
            }
        }
        if matches!(legacy, "corrected" | "same-second") {
            let corrected = forge
                .publish(push("corrected", 1, 13, waived_head.clone()))
                .await
                .unwrap();
            let corrected = forge.read_at(&corrected.place).await.unwrap().unwrap();
            assert_eq!(Rules.handle(&ctx, &corrected).await, Handled::Done);
            if legacy == "same-second" {
                clock.advance(Duration::seconds(1));
            }
        }
        if legacy == "same-pr-second" {
            let repeated = forge
                .publish(push("same-pr", 2, 12, waived_head.clone()))
                .await
                .unwrap();
            let repeated = forge.read_at(&repeated.place).await.unwrap().unwrap();
            assert_eq!(Rules.handle(&ctx, &repeated).await, Handled::Done);
            clock.advance(Duration::seconds(1));
        }
        let archived = ok(&ctx, &set("archive", "tasks_in_hand", json!(2))).await;
        ok(&ctx, &set("change", "tasks_in_hand", json!(3))).await;
        assert_eq!(current(&ctx).await["waivers"], stored()["waivers"]);

        let task = "doc.state.task.demo.691";
        let row = json!({"repo":"demo","issue":691,"pr":{"number":12,"head":older_head}});
        if state_first {
            let mut projected = row.clone();
            if matches!(legacy, "open" | "push") || stale_link && legacy.is_empty() {
                projected["pr"]["head"] = json!("c".repeat(40));
            }
            state.doc_create(task, projected).await.unwrap();
        }
        let newer = forge
            .publish(push(
                if legacy == "supplement" {
                    "untagged"
                } else {
                    "newer"
                },
                if legacy == "same-pr-second" { 3 } else { 2 },
                12,
                "c".repeat(40),
            ))
            .await
            .unwrap();
        let newer = forge.read_at(&newer.place).await.unwrap().unwrap();
        assert_eq!(Rules.handle(&ctx, &newer).await, Handled::Done);
        if legacy == "supplement" {
            assert_eq!(current(&ctx).await["waivers"], stored()["waivers"]);
            for (id, n, head) in [
                ("supplement", 2, "c"),
                ("other-1", 3, "d"),
                ("other-2", 4, "e"),
                ("replayed", 2, "c"),
            ] {
                clock.advance(Duration::seconds(1));
                let sent = forge
                    .publish(push(id, n, 12, head.repeat(40)))
                    .await
                    .unwrap();
                let event = forge.read_at(&sent.place).await.unwrap().unwrap();
                assert_eq!(Rules.handle(&ctx, &event).await, Handled::Done);
                assert_eq!(current(&ctx).await["waivers"], stored()["waivers"]);
            }
            let receipt = ctx
                .hub
                .doc_get("doc.rules.waiver-push-receipt.demo.12.2")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(receipt.value["at"], "20261229T120001Z");
            assert_eq!(receipt.value["issue"], 692);
            assert_eq!(receipt.value["issue_at"], "20261229T120002Z");
            let prefix = format!("doc.rules.waiver-binding.demo.692.{}.", "c".repeat(40));
            let keys = ctx.hub.doc_keys(&prefix).await.unwrap();
            assert_eq!(keys.len(), 1);
            let binding = ctx.hub.doc_get(&keys[0]).await.unwrap().unwrap();
            assert_eq!(binding.value["at"], receipt.value["issue_at"]);
            assert_eq!(binding.value["place"], receipt.value["issue_place"]);
        } else if stale_link {
            // Both PRs carried the waived head. The old task link is
            // insufficient to attribute the subsequent push to this waiver.
            ok(&ctx, &set("next", "tasks_in_hand", json!(4))).await;
            assert_eq!(current(&ctx).await["waivers"], stored()["waivers"]);
            let task_doc = state.doc_get(task).await.unwrap().unwrap();
            state
                .doc_update(
                    task,
                    json!({"repo":"demo","issue":691,"pr":{"number":13,"head":"d".repeat(40)}}),
                    task_doc.revision,
                )
                .await
                .unwrap();
            clock.advance(Duration::seconds(1));
            let moved = forge
                .publish(push("replacement-moved", 2, 13, "d".repeat(40)))
                .await
                .unwrap();
            let moved = forge.read_at(&moved.place).await.unwrap().unwrap();
            assert_eq!(Rules.handle(&ctx, &moved).await, Handled::Done);
            if legacy == "same-second" {
                assert_eq!(current(&ctx).await["waivers"], stored()["waivers"]);
            } else {
                assert!(current(&ctx).await.get("waivers").is_none());
            }
        } else if state_first {
            assert!(current(&ctx).await.get("waivers").is_none());
        } else if legacy == "late-link" {
            assert_eq!(current(&ctx).await["waivers"], stored()["waivers"]);
            let mut projected = row;
            projected["pr"]["head"] = json!("c".repeat(40));
            state.doc_create(task, projected).await.unwrap();
            clock.advance(Duration::seconds(1));
            store::expire(ctx.hub.as_ref(), clock.now()).await.unwrap();
            assert!(current(&ctx).await.get("waivers").is_none());
        } else {
            assert_eq!(current(&ctx).await["waivers"], stored()["waivers"]);
            clock.advance(Duration::seconds(1));
            let returned = forge
                .publish(push("return", 3, 12, waived_head))
                .await
                .unwrap();
            let returned = forge.read_at(&returned.place).await.unwrap().unwrap();
            assert_eq!(Rules.handle(&ctx, &returned).await, Handled::Done);
            // A late replay cannot displace the newer push while the task link is missing.
            assert_eq!(Rules.handle(&ctx, &older).await, Handled::Done);
            state.doc_create(task, row).await.unwrap();
            state
                .doc_create(
                    "doc.state.pr.demo.12",
                    json!({"repo":"demo","number":12,"head":"c".repeat(40),
                    "folded":{"id":"unrelated-wait","place":999}}),
                )
                .await
                .unwrap();
            ok(&ctx, &controller(revert("restore", &archived["revision"]))).await;
            assert_eq!(current(&ctx).await, json!({"tasks_in_hand":2}));
            let log = store::log(ctx.hub.as_ref()).await.unwrap();
            assert_eq!(
                log.last().unwrap()["keys"],
                json!(["tasks_in_hand", "waivers"])
            );
        }
    }
}

#[tokio::test]
async fn an_untagged_push_can_end_a_waiver_when_the_pr_itself_is_the_task() {
    let (hub, clock) = MemoryHub::scripted();
    let ctx = context(&hub);
    let forge = hub.connect("forge");
    let state = hub.connect("state");
    let mut doc = stored();
    doc["waivers"]["restore"]["issue"] = json!(12);
    let original = doc["waivers"]["restore"]["head"]
        .as_str()
        .unwrap()
        .to_owned();
    let moved = "d".repeat(40);
    clock.set("2026-12-29T11:59:59Z".parse().unwrap());
    ctx.hub.doc_create(RULES, doc).await.unwrap();
    for (n, head) in [(1, original), (2, moved.clone())] {
        if n == 2 {
            clock.advance(Duration::seconds(2));
            state
                .doc_create(
                    "doc.state.task.demo.12",
                    json!({"repo":"demo","issue":12,"pr":{"number":12,"head":moved}}),
                )
                .await
                .unwrap();
        }
        let found = forge
            .publish(
                Draft::new(
                    "evt.forge.pr",
                    json!({"kind":"pull-request-synchronized","push":n}),
                )
                .id(format!("pr-task-push-{n}"))
                .about(hgl_ai_kit::hub::About {
                    repo: Some("demo".into()),
                    pr: Some(12),
                    head: Some(head),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let event = forge.read_at(&found.place).await.unwrap().unwrap();
        assert_eq!(Rules.handle(&ctx, &event).await, Handled::Done);
    }
    assert!(current(&ctx).await.get("waivers").is_none());
}

#[tokio::test]
async fn revert_does_not_log_an_expired_waiver_absent_on_both_sides() {
    let (hub, clock) = MemoryHub::scripted();
    let ctx = context(&hub);
    clock.set("2026-12-30T11:59:59Z".parse().unwrap());
    ctx.hub.doc_create(RULES, stored()).await.unwrap();
    let archived = ok(&ctx, &set("archive", "tasks_in_hand", json!(2))).await;
    clock.advance(Duration::seconds(1));
    ok(&ctx, &set("cleanup", "tasks_in_hand", json!(3))).await;

    ok(&ctx, &revert("restore", &archived["revision"])).await;
    assert_eq!(current(&ctx).await, json!({"tasks_in_hand":2}));
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(log.last().unwrap()["keys"], json!(["tasks_in_hand"]));
}

#[tokio::test]
async fn no_waiver_history_when_no_service_reads_waivers() {
    let (bus, ctx) = fixture();
    let forge = bus.connect("forge");
    for (id, body, issue) in [
        ("open", json!({"kind":"pull-request-opened"}), Some(691)),
        (
            "push",
            json!({"kind":"pull-request-synchronized","push":1}),
            Some(691),
        ),
        (
            "unlinked",
            json!({"kind":"pull-request-synchronized","push":2}),
            None,
        ),
    ] {
        let sent = forge
            .publish(
                Draft::new("evt.forge.pr", body)
                    .id(id)
                    .about(hgl_ai_kit::hub::About {
                        repo: Some("demo".into()),
                        issue,
                        pr: Some(12),
                        head: Some("c".repeat(40)),
                        ..Default::default()
                    }),
            )
            .await
            .unwrap();
        let event = forge.read_at(&sent.place).await.unwrap().unwrap();
        assert_eq!(Rules.handle(&ctx, &event).await, Handled::Done);
    }
    let keys: Vec<_> = bus.writes().into_iter().map(|w| w.name).collect();
    assert!(keys.is_empty(), "{keys:?}");
}
