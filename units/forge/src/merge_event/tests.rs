use std::sync::Arc;

use crate::provider;
use serde_json::json;

use super::*;
use crate::http::scripted::Scripted;

const API: &str = "https://forge.example.test/api/v1";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MERGE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LATER_MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";
const LATER_HEAD: &str = "dddddddddddddddddddddddddddddddddddddddd";

fn fixture(name: &str) -> Value {
    serde_json::from_str::<Value>(include_str!("fixtures/deliveries.json")).unwrap()[name].clone()
}

fn stored_ref(number: u64, sha: &str) -> Value {
    json!([{"ref": format!("refs/pull/{number}/head"), "object": {"type": "commit", "sha": sha}}])
}

#[tokio::test]
async fn delivery_and_later_read_agree_on_the_historical_merge() {
    for (name, number, merge) in [("merge", 7, MERGE), ("fast_forward", 8, HEAD)] {
        let delivery = fixture(name);
        let mut advanced = delivery.clone();
        advanced["pull_request"]["base"]["sha"] = json!(LATER_MAIN);
        advanced["pull_request"]["head"]["sha"] = json!(LATER_HEAD);
        let mut deleted = advanced.clone();
        deleted["pull_request"]["head"] = json!({});
        let pr_url = format!("repos/Owner/alpha/pulls/{number}");
        let ref_url = format!("repos/Owner/alpha/git/refs/pull/{number}/head");
        let script = Arc::new(
            Scripted::new(API)
                .ok(&pr_url, &advanced["pull_request"].to_string())
                .ok(&ref_url, &stored_ref(number, HEAD).to_string()),
        );
        let forge = provider(script.clone());
        let fact = forge
            .read_merge_fact(number, "main")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fact.repo, "alpha");
        assert_eq!(fact.pr, Some(number));
        assert_eq!(fact.commit.as_deref(), Some(HEAD));
        let ForgeFact::PullRequestMerged { merge: payload } = &fact.forge else {
            panic!()
        };
        assert_eq!(payload.merge_commit, merge);
        assert_eq!(payload.resulting_main, merge);

        // Replays and snapshots of advanced or deleted branches yield the same fact.
        for body in [&delivery, &delivery, &advanced, &deleted] {
            let replay = forge
                .merge_from_delivery("main", body)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(replay, fact);
        }
        assert_eq!(
            script.calls(),
            [pr_url.as_str(), ref_url.as_str()].repeat(5)
        );
    }
}

#[tokio::test]
async fn ordinary_closes_and_other_branches_do_not_produce_a_merge() {
    let close = fixture("close");
    let merge = fixture("merge");
    let mut stable = merge;
    stable["pull_request"]["base"]["ref"] = json!("stable");

    let script = Arc::new(
        Scripted::new(API)
            .ok(
                "repos/Owner/alpha/pulls/9",
                &close["pull_request"].to_string(),
            )
            .ok(
                "repos/Owner/alpha/pulls/7",
                &stable["pull_request"].to_string(),
            )
            .ok(
                "repos/Owner/alpha/git/refs/pull/7/head",
                &stored_ref(7, HEAD).to_string(),
            ),
    );
    let forge = provider(script.clone());
    assert_eq!(
        forge.merge_from_delivery("main", &close).await.unwrap(),
        None
    );
    assert_eq!(
        forge.merge_from_delivery("main", &stable).await.unwrap(),
        None
    );
    assert!(script.calls().is_empty());
    assert_eq!(forge.read_merge_fact(9, "main").await.unwrap(), None);
    assert_eq!(forge.read_merge_fact(7, "main").await.unwrap(), None);
    assert!(
        forge
            .merge_from_delivery("stable", &stable)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn incomplete_or_invalid_merge_evidence_is_rejected() {
    let invalid = fixture("invalid_merge");
    let script = Arc::new(Scripted::new(API).ok(
        "repos/Owner/alpha/pulls/10",
        &invalid["pull_request"].to_string(),
    ));
    let forge = provider(script.clone());
    assert!(forge.merge_from_delivery("main", &invalid).await.is_err());

    let delivery = fixture("merge");
    let mut missing = delivery.clone();
    missing["pull_request"]
        .as_object_mut()
        .unwrap()
        .remove("merge_commit_sha");
    assert!(forge.merge_from_delivery("main", &missing).await.is_err());

    let mut incorrect_repo = delivery.clone();
    incorrect_repo["repository"]["full_name"] = json!("Other/Alpha");
    assert!(
        forge
            .merge_from_delivery("main", &incorrect_repo)
            .await
            .is_err()
    );
    assert!(script.calls().is_empty());
    assert!(forge.read_merge_fact(10, "main").await.is_err());

    let mut conflicting = delivery.clone();
    conflicting["pull_request"]["merge_commit_sha"] = json!(LATER_MAIN);
    let script = Arc::new(Scripted::new(API).ok(
        "repos/Owner/alpha/pulls/7",
        &delivery["pull_request"].to_string(),
    ));
    let forge = provider(script.clone());
    assert!(
        forge
            .merge_from_delivery("main", &conflicting)
            .await
            .is_err()
    );
    assert_eq!(script.calls(), ["repos/Owner/alpha/pulls/7"]);

    for reference in [json!([]), stored_ref(8, HEAD), stored_ref(7, "short")] {
        let script = Scripted::new(API)
            .ok(
                "repos/Owner/alpha/pulls/7",
                &delivery["pull_request"].to_string(),
            )
            .ok(
                "repos/Owner/alpha/git/refs/pull/7/head",
                &reference.to_string(),
            );
        let forge = provider(Arc::new(script));
        assert!(forge.read_merge_fact(7, "main").await.is_err());
        assert!(forge.merge_from_delivery("main", &delivery).await.is_err());
    }
}
