use serde_json::{Value, json};

use super::*;
use crate::forge::forgejo::parse_pr;

const HEAD: &str = "ffd2224861dbc2a7248caca026278e1ec043210b";
const MERGE: &str = "b1dca37858359097d3e5e2abf73d2784fa5c1272";
const ACK: &str = "20261207T175939Z hgl_spec #394 b1dca37858359097d3e5e2abf73d2784fa5c1272\t{\"tier\":null,\"batch\":null,\"dropped\":false,\"landed_via\":\"forge (hgl-lander, operator)\"}";
const REPO: &str = "example/hgl_spec";

fn pr() -> Value {
    json!({
        "number": 394, "state": "closed", "merged": true, "merged_at": "2026-12-07T17:59:39Z",
        "merge_commit_sha": MERGE, "mergeable": true, "draft": false,
        "head": {"ref":"codex/q365-gen13-readable", "sha":HEAD, "repo":{"full_name": REPO}},
        "base": {"ref":"main", "sha": MERGE, "repo":{"full_name": REPO}}
    })
}

fn observe(raw: Value, log: &str) -> Observation {
    let binding = Binding {
        pr: 394,
        head: HEAD.into(),
    };
    let pull = PullIdentity {
        pr: parse_pr(&raw).unwrap(),
        author: None,
        body: String::new(),
        base_repo: raw["base"]["repo"]["full_name"].as_str().map(str::to_owned),
    };
    reconcile("hgl_spec", REPO, "main", &binding, &pull, log)
}

#[test]
fn operator_ack_confirms_the_historical_merge_even_after_main_moves() {
    let mut advanced = pr();
    advanced["base"]["sha"] = json!("a".repeat(40));
    let expected = Observation::Confirmed(LandingProof {
        binding: Binding {
            pr: 394,
            head: HEAD.into(),
        },
        target_branch: "main".into(),
        merge: MERGE.into(),
        acknowledged_at: "20261207T175939Z".into(),
    });
    assert_eq!(observe(pr(), ACK), expected);
    assert_eq!(observe(advanced, &format!("{ACK}\n{ACK}")), expected);
}

#[test]
fn only_the_bound_pull_request_on_the_target_can_confirm() {
    for (pointer, value) in [
        ("/number", json!(395)),
        ("/base/repo/full_name", json!("example/other")),
        ("/base/ref", json!("staging")),
        ("/head/sha", json!("a".repeat(40))),
        ("/merge_commit_sha", Value::Null),
        ("/merged", json!(false)), // Plain close, even with a matching log row.
    ] {
        let mut fixture = pr();
        *fixture.pointer_mut(pointer).unwrap() = value;
        assert!(
            matches!(observe(fixture, ACK), Observation::Unconfirmed { .. }),
            "{pointer}"
        );
    }
}

#[test]
fn missing_partial_and_conflicting_acknowledgements_wait() {
    for log in [
        String::new(),
        ACK.replace("#394", "#395"),
        ACK.replace("hgl_spec", "other"),
        ACK.replace(MERGE, &MERGE[..8]),
        ACK.replace("20261207T175939Z", "invalid"),
        format!("{ACK}\n20261207T175939Z hgl_spec #394"),
        format!("{ACK}\n{}", ACK.replace(MERGE, &"a".repeat(40))),
    ] {
        assert!(
            matches!(observe(pr(), &log), Observation::Unconfirmed { .. }),
            "{log}"
        );
    }
}

#[test]
fn an_open_pull_waits_for_the_merge() {
    let mut open = pr();
    open["state"] = json!("open");
    open["merged"] = json!(false);
    open["merge_commit_sha"] = Value::Null;
    assert_eq!(observe(open.clone(), ""), Observation::Open);
    assert!(matches!(
        observe(open, ACK),
        Observation::Unconfirmed { .. }
    ));
}
