use super::*;
use serde_json::json;

fn example() -> (Value, Value) {
    let mark: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/lander/landing-attempt.v5.examples/ok/flow-with-waiver.json"
    ))
    .unwrap();
    let land = mark["land"].clone();
    let j = &land["members"][0]["judged"];
    let rules = json!({"flow":[{"id":"restore-service","when":{"repo":["de?o*"]},"steps":{"land":{"needs":["reviewed","merges","pull-request"]}},"set":j["omitted"][0]["set"]}],"waivers":{"restore":j["needs"][1]["waiver"]["value"]}});
    (land, rules)
}

#[test]
fn exceptions_must_still_match_at_the_final_decision() {
    let (mut land, rules) = example();
    let now = stamp("20261230T115959Z").unwrap();
    compare(&land, &rules, now).unwrap();
    assert!(compare(&land, &rules, stamp("20261230T120000Z").unwrap()).is_err());
    for (path, value) in [
        ("/flow/0/steps/land/needs/1", json!("tested")),
        ("/flow/0/set/rev", json!(41)),
        ("/flow/0/set/by", json!("another")),
        ("/flow/0/when/repo", json!(["other"])),
        ("/waivers", json!({})),
        ("/waivers/restore/set/reason", json!("changed")),
    ] {
        let mut changed = rules.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(compare(&land, &changed, now).is_err(), "{path}");
    }
    land["members"][0]["head"] = json!("c".repeat(40));
    assert!(compare(&land, &rules, now).is_err());
    assert!(legacy(&rules, "demo").is_err());
    legacy(&rules, "different").unwrap();
    legacy(&json!({}), "demo").unwrap();
}

#[test]
fn rules_of_another_revision_refuse_even_if_they_say_the_same() {
    let (land, rules) = example();
    let judged = land["rules_rev"].as_u64().unwrap();
    let err = final_rules(&land, &rules, judged + 1).unwrap_err();
    assert!(err.to_string().contains("rules_rev expected"), "{err:#}");
}

#[test]
fn only_one_of_two_changes_uses_the_review_waiver() {
    let (mut land, mut rules) = example();
    let mut second = land["members"][0].clone();
    second["pr"] = json!(14);
    second["issue"] = json!(13);
    second["judged"]["needs"][1] = json!({"name":"reviewed","proof":{"places":[],"bounds":[]}});
    land["members"].as_array_mut().unwrap().push(second);
    let now = stamp("20261230T115959Z").unwrap();
    compare(&land, &rules, now).unwrap();
    rules["waivers"]["restore"]["issue"] = json!(13);
    assert!(compare(&land, &rules, now).is_err());
}

#[test]
fn v5_examples_use_scoped_refusals_and_require_exact_rules() {
    for text in [
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v5.examples/ok/flow-with-waiver.json"
        ),
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v5.examples/ok/units-gate.json"
        ),
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v5.examples/ok/train-tested-waiver.json"
        ),
    ] {
        let mut mark: Value = serde_json::from_str(text).unwrap();
        let read = |m: &Value| {
            super::super::Mark::read(&format!("lander mark\n\n{m}"), |_, v2| assert!(v2))
        };
        read(&mark).unwrap();
        mark["land"]["rules_rev"] = json!(44);
        assert!(read(&mark).is_err());
    }
}

#[test]
fn a_train_waiver_must_cover_even_the_member_that_omits_tested() {
    let mark: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/lander/landing-attempt.v5.examples/ok/train-tested-waiver.json"
    ))
    .unwrap();
    let mut land = mark["land"].clone();
    let a = &land["members"][0]["judged"];
    let b = &land["members"][1]["judged"];
    let rules = json!({"flow":[
 {"id":a["row"]["id"],"steps":{"land":{"needs":["pull-request","merges","tested"]}},"set":a["omitted"][0]["set"]},
 {"id":b["row"]["id"],"steps":{"land":{"needs":["pull-request","merges"]}},"set":b["omitted"][0]["set"]}],
 "waivers":{"restore-tests-1":a["needs"][2]["waiver"]["value"],"restore-tests-2":b["tested_waiver"]["value"]}});
    let now = stamp("20261230T115959Z").unwrap();
    compare(&land, &rules, now).unwrap();
    land["members"][1]["judged"]
        .as_object_mut()
        .unwrap()
        .remove("tested_waiver");
    assert!(compare(&land, &rules, now).is_err());
}

#[test]
fn differences_name_the_exception_field_and_both_values() {
    let (mut land, rules) = example();
    let now = stamp("20261230T115959Z").unwrap();
    for (path, field) in [
        (
            "/members/0/judged/needs/1/waiver/value/set/by",
            "waiver restore.set.by",
        ),
        ("/members/0/judged/omitted/0/set/by", "omission set.by"),
    ] {
        *land.pointer_mut(path).unwrap() = json!("other");
        let err = format!("{:#}", compare(&land, &rules, now).unwrap_err());
        for part in [field, "expected", "operator", "received", "other"] {
            assert!(err.contains(part), "{err}")
        }
        *land.pointer_mut(path).unwrap() = json!("operator");
    }
}

#[test]
fn review_and_signoff_do_not_borrow_each_others_bounds() {
    let mark: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/lander/landing-attempt.v5.examples/ok/units-gate.json"
    ))
    .unwrap();
    let mut bounds: Vec<Bound> =
        serde_json::from_value(mark["land"]["evidence"]["hub"].clone()).unwrap();
    let mut m = mark["land"]["members"][0].clone();
    for subject in [
        "evt.roles.blocked",
        "evt.roles.done",
        "evt.coordinator.decision",
    ] {
        let index = bounds
            .iter()
            .position(|b| b.subject == subject)
            .unwrap_or_else(|| {
                let mut extra = bounds[0].clone();
                extra.subject = subject.into();
                bounds.push(extra);
                bounds.len() - 1
            });
        assert!(bound(None, "reviewed", &bounds, subject));
        assert!(!bound(Some(&m), "reviewed", &bounds, subject));
        m["judged"]["needs"][1]["proof"]["bounds"]
            .as_array_mut()
            .unwrap()
            .push(json!(index));
        assert!(bound(Some(&m), "reviewed", &bounds, subject));
    }
    assert!(bound(Some(&m), "signed", &bounds, "evt.roles.blocked"));
    m["judged"]["needs"][2]["proof"]["bounds"] = json!([]);
    assert!(!bound(Some(&m), "signed", &bounds, "evt.roles.blocked"));
}

#[test]
fn a_group_of_one_needs_train_membership_and_the_full_proof() {
    for (lander, valid) in [
        (json!({}), true),
        (json!({"write_scoped":true}), true),
        (
            json!({"group_proof":{"Demo":"full"},"train_repositories":{"demo":true}}),
            true,
        ),
        (
            json!({"group_proof":{"other":"compile"},"train_repositories":{"other":false}}),
            true,
        ),
        (json!({"group_proof":{"Demo":"compile"}}), false),
        (json!({"group_proof":{"demo":"unknown"}}), false),
        (json!({"group_proof":{"demo":"full","Demo":"full"}}), false),
        (json!({"group_proof":"full"}), false),
        (json!({"train_repositories":{"demo":false}}), false),
        (json!({"train_repositories":{"demo":null}}), false),
        (json!({"train_repositories":["demo"]}), false),
        (json!(null), false),
    ] {
        let rules = json!({"lander":lander});
        assert_eq!(full_train(&rules, "demo").is_ok(), valid, "{rules}");
    }
    full_train(&json!({}), "demo").unwrap();
}
