//! The names of `repos`, `queue_priority` and `triage.repos` (hgl-ai#4579).
use super::{deputy::refused, *};

#[tokio::test]
async fn each_name_is_in_repos_and_none_comes_twice() {
    let (_, ctx) = fixture();
    // Without `repos` any name may have priority, and none gets passes.
    ok(&ctx, &set("any", "queue_priority", json!(["b"]))).await;
    ok(&ctx, &set("empty", "triage", json!({"repos":[]}))).await;
    ok(&ctx, &set("none", "triage", json!({"new_issues":5}))).await;
    let triage = |names: &[&str]| json!({"repos":names});
    refused(
        &ctx,
        &set("early", "triage", triage(&["a"])),
        "triage.repos names a, which is not in repos",
    )
    .await;
    ok(&ctx, &set("repos", "repos", json!(["a", "b", "c"]))).await;
    ok(&ctx, &set("triage", "triage", triage(&["c", "a"]))).await;
    for (i, (key, value, why)) in [
        ("repos", json!(["a", "b", "c", "a"]), "repos names a twice"),
        (
            "queue_priority",
            json!(["b", "gone"]),
            "queue_priority names gone, which is not in repos",
        ),
        (
            "triage",
            triage(&["a", "c", "a"]),
            "triage.repos names a twice",
        ),
        (
            "triage",
            triage(&["a", "gone"]),
            "triage.repos names gone, which is not in repos",
        ),
        // The other side of each pair.
        (
            "repos",
            json!(["a", "c"]),
            "queue_priority names b, which is not in repos",
        ),
        (
            "repos",
            json!(["a", "b"]),
            "triage.repos names c, which is not in repos",
        ),
        (
            "repos",
            Value::Null,
            "triage.repos names c, which is not in repos",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        refused(&ctx, &set(&format!("bad{i}"), key, value), why).await;
    }
    // Once no list has the name, it can go.
    ok(&ctx, &set("fewer", "triage", triage(&["a"]))).await;
    ok(&ctx, &set("drop", "repos", json!(["b", "a"]))).await;
}

/// Earlier versions checked neither list against `repos`.
#[tokio::test]
async fn stored_names_that_are_not_in_repos_block_nothing_else() {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let stored = json!({
        "repos":["a", "a"],
        "queue_priority":["gone"],
        "triage":{"repos":["lost", "lost"]},
    });
    h.doc_create(RULES, stored.clone()).await.unwrap();
    let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    // Nor does another field of the section count as a change of its list.
    let mut triage = stored["triage"].clone();
    triage["new_issues"] = json!(5);
    ok(&ctx, &set("field", "triage", triage)).await;
    recover_latest(&ctx).await;

    let why = "queue_priority names gone, which is not in repos";
    let still = set("still", "queue_priority", json!(["a", "gone"]));
    let refusal = Rules.request(&ctx, &still).await;
    assert_eq!(refusal, Reply::refused(why));
    let mut conditional = still.clone();
    conditional.env.id = "conditional".into();
    conditional.body["if_revision"] = json!(h.doc_get(RULES).await.unwrap().unwrap().revision);
    assert_eq!(Rules.request(&ctx, &conditional).await, refusal);
    ok(&ctx, &set("queue", "queue_priority", json!(["a"]))).await;
    ok(&ctx, &set("triage", "triage", json!({"repos":["a"]}))).await;
    ok(&ctx, &set("repos", "repos", json!(["a", "gone"]))).await;

    let before = h.doc_get(RULES).await.unwrap();
    let events = bus.stored().len();
    let repeated = refusal.repeated();
    assert_eq!(Rules.request(&ctx, &still).await, repeated);
    assert_eq!(Rules.request(&ctx, &conditional).await, repeated);
    assert_eq!(h.doc_get(RULES).await.unwrap(), before);
    assert_eq!(current(&ctx).await["queue_priority"], json!(["a"]));
    assert_eq!(bus.stored().len(), events);

    // A revert may not bring the settled lists back.
    let back = revert("back", &kept["revision"]);
    refused(&ctx, &back, "repos names a twice").await;
    ok(&ctx, &set("one", "repos", json!(["a"]))).await;
    ok(&ctx, &set("restored", "repos", json!(["a", "gone"]))).await;
    let mut fresh = still;
    fresh.env.id = "fresh".into();
    assert_eq!(ok(&ctx, &fresh).await["state"], "changed");
}

#[tokio::test]
async fn a_revert_brings_back_no_name_that_is_not_in_repos() {
    let (_, ctx) = fixture();
    let stored = json!({"repos":["a"], "triage":{"repos":["lost"]}});
    ctx.hub.doc_create(RULES, stored).await.unwrap();
    let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    ok(&ctx, &set("settle", "triage", json!({"repos":["a"]}))).await;
    refused(
        &ctx,
        &revert("back", &kept["revision"]),
        "triage.repos names lost, which is not in repos",
    )
    .await;
}

/// `hosts.order` has each class once (hgl-ai#8599).
#[tokio::test]
async fn a_class_stands_once_in_the_order_of_hosts() {
    let (_, ctx) = fixture();
    let order = |id: &str, names: &[&str]| set(id, "hosts", json!({"order":names}));
    ok(&ctx, &order("once", &["gate", "ready"])).await;
    let twice = order("twice", &["gate", "ready", "gate"]);
    refused(&ctx, &twice, "hosts.order names gate twice").await;
    assert_eq!(
        current(&ctx).await["hosts"],
        json!({"order":["gate","ready"]})
    );
}

#[tokio::test]
async fn a_stored_class_that_comes_twice_blocks_nothing_else() {
    let (_, ctx) = fixture();
    let stored = json!({"hosts":{"order":["gate","gate"]}});
    ctx.hub.doc_create(RULES, stored).await.unwrap();
    ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    ok(&ctx, &set("closed", "hosts.closed.host-a", json!(["demo"]))).await;
    ok(&ctx, &set("fixed", "hosts", json!({"order":["gate"]}))).await;
}
