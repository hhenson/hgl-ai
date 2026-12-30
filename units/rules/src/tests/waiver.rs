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
