//! The order of the two `hub_store` shares in `stall_limits` (hgl-ai#8418).
use super::{
    deputy::refused,
    standing::{EXAMPLES, example, holding},
    *,
};
use std::collections::BTreeMap;

const FIRST: &str = "stall_limits.hub_store_percent";
const CRITICAL: &str = "stall_limits.hub_store_critical_percent";

#[tokio::test]
async fn each_hub_store_example_is_judged_as_its_folder_says() {
    let (mut good, mut bad) = (0, BTreeMap::new());
    for path in inputs::CONTRACTS.keys() {
        let Some((folder, name)) = path
            .strip_prefix(EXAMPLES)
            .and_then(|rest| rest.strip_suffix(".json")?.split_once('/'))
            .filter(|(folder, name)| *folder != "bad" && name.starts_with("hub-store"))
        else {
            continue;
        };
        let doc = example(&format!("{folder}/{name}"));
        validate::typed(&doc).unwrap_or_else(|e| panic!("{path}: {e}"));
        let (_, ctx) = fixture();
        let edit = set(name, "stall_limits", doc["stall_limits"].clone());
        if folder == "ok" {
            ok(&ctx, &edit).await;
            good += 1;
        } else {
            refuse(&ctx, &edit).await;
            bad.insert(name, Rules.request(&ctx, &edit).await.reason.unwrap());
        }
    }
    assert!(good > 0);
    for (name, critical, first) in [
        ("hub-store-critical-not-above-first", "80", "80"),
        (
            "hub-store-first-above-default-critical",
            "90, the default",
            "95",
        ),
    ] {
        let why = format!("{CRITICAL} ({critical}) must be above {FIRST} ({first})");
        let reason = bad.remove(name).unwrap();
        assert!(reason.contains(&why), "{reason}, not {why}");
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// The section is set as a whole.
fn limits(id: &str, value: Value) -> Message {
    set(id, "stall_limits", value)
}

#[tokio::test]
async fn one_row_is_checked_against_the_default_of_the_other() {
    let (_, ctx) = fixture();
    refused(
        &ctx,
        &limits("low", json!({"hub_store_critical_percent":70})),
        &format!("{CRITICAL} (70) must be above {FIRST} (70, the default)"),
    )
    .await;
    ok(
        &ctx,
        &limits("above", json!({"hub_store_critical_percent":71})),
    )
    .await;
    let both = json!({"hub_store_percent":95,"hub_store_critical_percent":96});
    ok(&ctx, &limits("both", both)).await;
    // Without its row the critical share is the default again.
    refused(
        &ctx,
        &limits("absent", json!({"hub_store_percent":95})),
        &format!("{CRITICAL} (90, the default) must be above {FIRST} (95)"),
    )
    .await;
    ok(&ctx, &limits("lower", json!({"hub_store_percent":89}))).await;
    ok(&ctx, &limits("none", Value::Null)).await;
}

/// Earlier versions stored the pair unchecked.
#[tokio::test]
async fn a_stored_pair_in_another_order_blocks_nothing_else() {
    let stored = example("reader-bad/hub-store-first-above-default-critical");
    let ctx = holding(&stored).await;
    let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    // Nor does another row of the section count as a change of the pair.
    let mut row = stored["stall_limits"].clone();
    row["turn_timeout"] = json!("3h");
    ok(&ctx, &limits("row", row)).await;
    recover_latest(&ctx).await;
    let why = "must be above";
    refused(&ctx, &limits("still", json!({"hub_store_percent":94})), why).await;
    ok(&ctx, &limits("right", json!({"hub_store_percent":80}))).await;
    // A revert may not bring it back.
    refused(&ctx, &revert("back", &kept["revision"]), why).await;
}
