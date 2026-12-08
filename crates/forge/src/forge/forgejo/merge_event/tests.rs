use std::sync::Arc;

use hgl_ai_proto::{Event, Kind, Note, Seat};
use serde_json::json;

use super::*;
use crate::forge::http::scripted::Scripted;
use crate::forge::{ForgeProvider, RoleCredential};

const WEB: &str = "https://forge.example.test";
const API: &str = "https://forge.example.test/api/v1";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MERGE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LATER_MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";
const LATER_HEAD: &str = "dddddddddddddddddddddddddddddddddddddddd";
const AT: &str = "20261205T041100Z";

fn fixture(name: &str) -> Value {
    serde_json::from_str::<Value>(include_str!("fixtures/deliveries.json")).unwrap()[name].clone()
}

fn repo() -> ResolvedRepo {
    ResolvedRepo::new("alpha", ForgeProvider::Forgejo, "Owner", WEB, API, "")
}

fn provider(script: Arc<Scripted>) -> ForgejoForge<'static> {
    let mut forge =
        ForgejoForge::with_transport(script, repo(), RoleCredential::default()).unwrap();
    forge.token = Some("test-token".into());
    forge
}

fn stored_ref(number: u64, sha: &str) -> Value {
    json!([{"ref": format!("refs/pull/{number}/head"), "object": {"type": "commit", "sha": sha}}])
}

#[tokio::test]
async fn delivery_later_read_and_lander_agree_on_the_historical_merge() {
    for (name, number, merge) in [("merge", 7, MERGE), ("fast_forward", 8, HEAD)] {
        let delivery = fixture(name);
        let fact = merge_from_delivery(&repo(), "main", &delivery)
            .unwrap()
            .unwrap();
        let event = fact.clone().into_event(AT.into(), "forge-adaptor".into());
        event.check().unwrap();

        let mut later = delivery["pull_request"].clone();
        later["base"]["sha"] = json!(LATER_MAIN);
        later["head"]["sha"] = json!(LATER_HEAD);
        let pr_url = format!("repos/Owner/alpha/pulls/{number}");
        let ref_url = format!("repos/Owner/alpha/git/refs/pull/{number}/head");
        let script = Arc::new(
            Scripted::new(API)
                .ok(&pr_url, &delivery["pull_request"].to_string())
                .ok(&pr_url, &later.to_string())
                .ok(&ref_url, &stored_ref(number, HEAD).to_string()),
        );
        let forge = provider(script.clone());
        for _ in 0..2 {
            let read = forge
                .read_merge_fact(number, "main")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(read, fact);
            assert_eq!(read.into_event(AT.into(), "forge-adaptor".into()), event);
        }
        assert_eq!(
            script.calls(),
            [pr_url.clone(), ref_url.clone(), pr_url, ref_url]
        );

        let mut landed = Note::new(
            Seat::new("controller").unwrap(),
            Seat::broadcast(),
            Kind::Landed,
            "landed",
        );
        landed.created_at = AT.to_owned();
        landed.repo = Some("alpha".into());
        landed.issue = 100;
        landed.pr = Some(number);
        landed.head = Some(HEAD.into());
        landed.base = Some(merge.into());
        let event_from_note = Event::for_note(&landed).unwrap();
        assert_eq!(event.id, event_from_note.id);
        assert_eq!(event.repo, event_from_note.repo);
        assert_eq!(event.pr, Some(number));
        assert_eq!(event.pr, event_from_note.pr);
        assert_eq!(event.commit.as_deref(), Some(HEAD));
        assert_eq!(event.commit, event_from_note.commit);
        assert_eq!(event.merge, event_from_note.merge);
        let payload = event.merge.unwrap();
        assert_eq!(payload.merge_commit, merge);
        assert_eq!(payload.resulting_main, merge);

        // The receiver passes only the body to normalization. A new delivery ID
        // and publisher stamp leave the identity of that same body unchanged.
        for (delivery_id, body, at) in [
            ("delivery-a", &delivery, AT),
            ("delivery-b", &delivery, "20261206T041100Z"),
        ] {
            let replay = merge_from_delivery(&repo(), "main", body).unwrap().unwrap();
            assert_eq!(
                replay.into_event(at.into(), "forge-adaptor".into()).id,
                event.id,
                "delivery {delivery_id}"
            );
        }
    }
}

#[tokio::test]
async fn ordinary_closes_and_other_branches_do_not_produce_a_merge() {
    let close = fixture("close");
    let merge = fixture("merge");
    assert_eq!(merge_from_delivery(&repo(), "main", &close).unwrap(), None);
    assert_eq!(
        merge_from_delivery(&repo(), "stable", &merge).unwrap(),
        None
    );
    let mut stable = merge;
    stable["pull_request"]["base"]["ref"] = json!("stable");
    assert!(
        merge_from_delivery(&repo(), "stable", &stable)
            .unwrap()
            .is_some()
    );

    let script = Scripted::new(API)
        .ok(
            "repos/Owner/alpha/pulls/9",
            &close["pull_request"].to_string(),
        )
        .ok(
            "repos/Owner/alpha/pulls/7",
            &stable["pull_request"].to_string(),
        );
    let forge = provider(Arc::new(script));
    assert_eq!(forge.read_merge_fact(9, "main").await.unwrap(), None);
    assert_eq!(forge.read_merge_fact(7, "main").await.unwrap(), None);
}

#[tokio::test]
async fn incomplete_or_invalid_merge_evidence_is_rejected() {
    let invalid = fixture("invalid_merge");
    assert!(merge_from_delivery(&repo(), "main", &invalid).is_err());
    let script = Scripted::new(API).ok(
        "repos/Owner/alpha/pulls/10",
        &invalid["pull_request"].to_string(),
    );
    assert!(
        provider(Arc::new(script))
            .read_merge_fact(10, "main")
            .await
            .is_err()
    );

    let delivery = fixture("merge");
    for (pointer, bad) in [
        ("/head/sha", Value::Null),
        ("/base/sha", Value::Null),
        ("/base/sha", json!(LATER_MAIN)),
        ("/merge_commit_sha", Value::Null),
    ] {
        let mut invalid = delivery.clone();
        *invalid["pull_request"].pointer_mut(pointer).unwrap() = bad;
        assert!(
            merge_from_delivery(&repo(), "main", &invalid).is_err(),
            "{pointer}"
        );
    }

    let mut incorrect_repo = delivery.clone();
    incorrect_repo["repository"]["full_name"] = json!("Other/Alpha");
    assert!(merge_from_delivery(&repo(), "main", &incorrect_repo).is_err());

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
        assert!(
            provider(Arc::new(script))
                .read_merge_fact(7, "main")
                .await
                .is_err()
        );
    }
}
