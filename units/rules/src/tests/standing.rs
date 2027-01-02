//! The places of a standing role and its margins (hgl-ai#7225).
use super::{deputy::refused, *};
use std::collections::BTreeMap;

pub(super) const EXAMPLES: &str = "rules/doc.rules.v2.examples/";

pub(super) fn example(name: &str) -> Value {
    serde_json::from_str(&inputs::CONTRACTS[&format!("{EXAMPLES}{name}.json")]).unwrap()
}
fn check(doc: &Value) -> anyhow::Result<()> {
    crate::standing::check(doc, &json!({}))
}
fn fault(doc: &Value) -> String {
    check(doc).unwrap_err().to_string()
}
/// The contract's example with three places in the architect's row.
fn three() -> Value {
    example("ok/standing-second-provider")
}
/// A hub that holds `doc` as an earlier version stored it.
pub(super) async fn holding(doc: &Value) -> Ctx {
    let (_, ctx) = fixture();
    ctx.hub.doc_create(RULES, doc.clone()).await.unwrap();
    ctx
}

#[test]
fn each_standing_example_is_judged_as_its_folder_says() {
    let mut seen = BTreeMap::new();
    let mut good = 0;
    for (path, text) in inputs::CONTRACTS.iter() {
        let Some((folder, name)) = path
            .strip_prefix(EXAMPLES)
            .and_then(|rest| rest.split_once('/'))
            .filter(|(folder, name)| *folder != "bad" && name.starts_with("standing-"))
        else {
            continue;
        };
        let doc: Value = serde_json::from_str(text).unwrap();
        validate::typed(&doc).unwrap_or_else(|e| panic!("{path}: {e}"));
        if folder == "ok" {
            check(&doc).unwrap_or_else(|e| panic!("{path}: {e}"));
            good += 1;
        } else {
            seen.insert(name, fault(&doc));
        }
    }
    assert!(good > 0);
    for (name, why) in [
        (
            "standing-place-twice.json",
            "seat architect: then names a place that the list has already: claude-a with model-a",
        ),
        (
            "standing-place-unknown-account.json",
            "seat architect: then names an unknown account: claude-z",
        ),
        (
            "standing-return-not-above-leave.json",
            "standing.return_pct (20) must be more than standing.leave_pct (20)",
        ),
    ] {
        assert_eq!(seen.get(name).map(String::as_str), Some(why), "{name}");
    }
}

#[test]
fn a_later_place_is_checked_as_the_rows_own() {
    let with = |place: Value| {
        let mut doc = three();
        doc["accounts"]["kimi-a"] = json!({"host":"host-a","user":"hgl","runtime":"kimi"});
        doc["seat"][0]["then"][1] = place;
        doc
    };
    for (place, why) in [
        (
            json!({"account":"codex-b","model":"gone"}),
            "an unknown model: gone",
        ),
        (
            json!({"account":"kimi-a","model":"model-b","effort":"huge"}),
            "an invalid kimi effort for kimi-a",
        ),
        // The place before it in `then`, with another effort.
        (
            json!({"account":"claude-b","model":"model-a","effort":"low"}),
            "a place that the list has already: claude-b with model-a",
        ),
    ] {
        let found = fault(&with(place));
        assert!(found.ends_with(why), "{found}, not {why}");
    }
    for place in [
        json!({"account":"kimi-a","model":"model-b","effort":"max"}),
        json!({"account":"kimi-a","model":"model-b"}),
        // Another runtime's efforts are not known here.
        json!({"account":"codex-b","model":"model-b","effort":"huge"}),
        // The row's account with another model, and its model on another account.
        json!({"account":"claude-a","model":"model-b"}),
        json!({"account":"codex-b","model":"model-a"}),
    ] {
        check(&with(place)).unwrap();
    }
}

#[test]
fn a_rows_family_is_of_its_own_place() {
    let mut doc = three();
    doc["seat"][0]["family"] = json!("family-a");
    validate::typed(&doc).unwrap();
    check(&doc).unwrap();
    doc["seat"][0]["family"] = json!("family-b");
    assert!(validate::typed(&doc).is_err());
}

#[test]
fn only_a_v3_control_seat_has_places() {
    for row in [
        json!({"name":"architect","role":"architect","runtime":"claude","model":"model-a"}),
        json!({"name":"pins","role":"pin-updater"}),
        json!({"name":"worker","role":"implementor","account":"claude-a","model":"model-a"}),
    ] {
        let mut doc = three();
        doc["seat"] = json!([row]);
        doc["seat"][0]["then"] = json!([{"account":"codex-b","model":"model-b"}]);
        assert!(validate::typed(&doc).is_err(), "{row}");
    }
}

#[test]
fn an_absent_margin_counts_with_its_default() {
    for (standing, good) in [
        (json!({}), true),
        (json!({"leave_pct":19.5}), true),
        (json!({"leave_pct":20}), false),
        (json!({"return_pct":5.5}), true),
        (json!({"return_pct":5}), false),
        (json!({"leave_pct":0,"return_pct":0}), false),
        (json!({"leave_pct":30,"return_pct":40}), true),
    ] {
        let doc = json!({"standing":standing});
        assert_eq!(check(&doc).is_ok(), good, "{doc}");
    }
}

#[tokio::test]
async fn the_controller_sets_the_margins_and_not_the_places() {
    let ctx = holding(&three()).await;
    let margins = json!({"leave_pct":10,"return_pct":30});
    ok(&ctx, &controller(set("margins", "standing", margins))).await;
    let bad = controller(set("bad", "standing", json!({"leave_pct":20})));
    refused(&ctx, &bad, "standing.return_pct (20)").await;

    let mut seats = three()["seat"].clone();
    seats[0]["then"].as_array_mut().unwrap().pop();
    let why = "only the owner and the operator may set seat";
    let places = controller(set("places", "seat", seats.clone()));
    refused(&ctx, &places, why).await;
    ok(&ctx, &set("places-op", "seat", seats)).await;
}

#[tokio::test]
async fn what_a_later_place_names_stays() {
    let ctx = holding(&three()).await;
    for (id, key, why) in [
        (
            "account",
            "accounts.codex-b",
            "then names an unknown account: codex-b",
        ),
        (
            "model",
            "models.model-b",
            "then names an unknown model: model-b",
        ),
    ] {
        refused(&ctx, &set(id, key, Value::Null), why).await;
    }
}

#[tokio::test]
async fn a_row_added_elsewhere_clears_a_stored_fault() {
    let mut stored = three();
    let models = stored["models"].as_object_mut().unwrap();
    let model = models.remove("model-b").unwrap();
    let ctx = holding(&stored).await;
    let why = "then names an unknown model: model-b";
    let mut seats = stored["seat"].clone();
    seats[0]["effort"] = json!("low");
    refused(&ctx, &set("early", "seat", seats.clone()), why).await;
    ok(&ctx, &set("model", "models.model-b", model)).await;
    assert_eq!(current(&ctx).await["seat"], stored["seat"]);
    ok(&ctx, &set("seat", "seat", seats)).await;
    refused(&ctx, &set("gone", "models.model-b", Value::Null), why).await;
}

/// Earlier versions stored both sections unchecked.
#[tokio::test]
async fn a_stored_fault_blocks_nothing_else() {
    for (name, key, why) in [
        ("standing-place-twice", "seat", "the list has already"),
        ("standing-place-unknown-account", "seat", "unknown account"),
        (
            "standing-return-not-above-leave",
            "standing",
            "standing.return_pct",
        ),
    ] {
        let stored = example(&format!("reader-bad/{name}"));
        let ctx = holding(&stored).await;
        let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
        assert_eq!(current(&ctx).await[key], stored[key], "{name}");
        recover_latest(&ctx).await;
        // A change of the section must leave no fault, and a revert may not bring it back.
        let mut still = stored[key].clone();
        if key == "seat" {
            still[0]["effort"] = json!("low");
        } else {
            still["leave_pct"] = json!(21);
        }
        refused(&ctx, &set("still", key, still), why).await;
        ok(&ctx, &set("right", key, three()[key].clone())).await;
        refused(&ctx, &revert("back", &kept["revision"]), why).await;
    }
}
