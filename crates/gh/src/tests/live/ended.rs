//! hgl-ai#538: a pull request merged in the GitHub UI, or an issue closed, ends its task:
//! the coordinator sends the `landed` or `closed` note to `all`, once.

use hgl_ai_proto::{TaskKey, TreeRecord};
use serde_json::json;

use super::*;
use crate::coord::ended::{self, KEY_ENDED};

const HEAD: &str = "1111111111111111111111111111111111111111";

fn tree(issue: u64, review: bool, seat: &str) -> TreeRecord {
    TreeRecord {
        host: "lab1".into(),
        seat: Seat::new(seat).unwrap(),
        task: TaskKey {
            repo: "alpha".into(),
            issue,
        },
        review,
        path: format!("/w/{seat}/alpha-{issue}"),
        branch: (!review).then(|| format!("codex/q{issue}-fix")),
        created_at: "20261130T100000Z".into(),
        size_bytes: 0,
        families: Vec::new(),
        class: None,
        class_seq: None,
        seq: None,
        handoff_seq: None,
    }
}

/// Issue 980 closed by its pull request 12, merged in the UI; review tree 12 with it;
/// issue 981 closed without a pull request; issue 982 still open.
fn github() -> FakeGh {
    let pr = json!({"__typename": "PullRequest", "number": 12, "state": "MERGED",
        "mergedAt": "2026-11-30T12:00:00Z", "closedAt": "2026-11-30T12:00:00Z",
        "headRefOid": HEAD, "mergeCommit": {"oid": MERGE}});
    let data = json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4900, "resetAt": "2026-11-30T13:00:00Z"},
        "t0": {"item": pr},
        "t1": {"item": {"__typename": "Issue", "state": "CLOSED", "closedAt": "2026-11-30T12:00:05Z"},
               "b0": {"nodes": [pr]}},
        "t2": {"item": {"__typename": "Issue", "state": "CLOSED", "closedAt": "2026-11-30T12:30:00Z"},
               "b0": {"nodes": []}},
        "t3": {"item": {"__typename": "Issue", "state": "OPEN", "closedAt": null},
               "b0": {"nodes": [{"number": 14, "state": "OPEN", "headRefOid": HEAD}]}},
    }});
    FakeGh::default().on("query Ended", &data.to_string())
}

fn alpha() -> crate::Settings {
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s
}

async fn ends(b: &Bus) -> Vec<(Kind, u64, String)> {
    b.read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.note.kind.ends_task())
        .map(|n| (n.note.kind, n.note.issue, n.note.sender.to_string()))
        .collect()
}

#[tokio::test]
async fn a_ui_merge_and_closed_issues_end_their_tasks_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    for t in [
        tree(12, true, "r1"),
        tree(980, false, "w1"),
        tree(981, false, "w2"),
        tree(982, false, "w3"),
    ] {
        b.tree_put(&t).await.unwrap();
    }
    let gh = github();
    ended::round(&gh, &s, &b).await.unwrap();
    let call = gh.calls().pop().unwrap();
    assert!(call.contains("-f b1_0=codex/q980-fix"), "{call}");
    let want = vec![
        (Kind::Landed, 12, "coord".to_string()),
        (Kind::Landed, 980, "coord".to_string()),
        (Kind::Closed, 981, "coord".to_string()),
    ];
    assert_eq!(ends(&b).await, want);
    let landed = b
        .read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.note.issue == 980)
        .unwrap();
    assert_eq!(landed.note.base.as_deref(), Some(MERGE));
    assert!(landed.note.body.contains("pull request #12 merged"));

    // The next round, the trees not yet removed: nothing new.
    ended::round(&gh, &s, &b).await.unwrap();
    assert_eq!(ends(&b).await, want);

    // A restart between the send and the record: the resend is the same message.
    b.state_update(
        KEY_ENDED,
        "",
        b.state_get(KEY_ENDED).await.unwrap().unwrap().revision,
    )
    .await
    .unwrap();
    ended::round(&gh, &s, &b).await.unwrap();
    assert_eq!(ends(&b).await, want, "the hub dropped the copies");

    // Trees removed: their records are forgotten.
    for t in [
        tree(12, true, "r1"),
        tree(980, false, "w1"),
        tree(981, false, "w2"),
    ] {
        b.tree_del(&t.key()).await.unwrap();
    }
    let open = json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4900, "resetAt": "2026-11-30T13:00:00Z"},
        "t0": {"item": {"__typename": "Issue", "state": "OPEN", "closedAt": null}, "b0": {"nodes": []}},
    }});
    let gh = FakeGh::default().on("query Ended", &open.to_string());
    ended::round(&gh, &s, &b).await.unwrap();
    assert_eq!(ends(&b).await, want);
    let left = b.state_get(KEY_ENDED).await.unwrap().map(|e| e.value);
    assert!(left.as_deref().is_none_or(str::is_empty), "{left:?}");
}

#[tokio::test]
async fn a_merge_by_gh_land_is_left_to_it() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    b.tree_put(&tree(12, true, "r1")).await.unwrap();
    b.tree_put(&tree(980, false, "w1")).await.unwrap();
    store::put_latest(
        &b,
        state::KEY_LANDED,
        &format!(
            "{}\n",
            state::landed_line("20261130T120000Z", "alpha", 12, MERGE)
        ),
    )
    .await
    .unwrap();
    let gh = github();
    ended::round(&gh, &s, &b).await.unwrap();
    assert!(ends(&b).await.is_empty());
}

#[tokio::test]
async fn the_coordinator_round_sends_the_ends() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    b.tree_put(&tree(981, false, "w2")).await.unwrap();
    let data = json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4900, "resetAt": "2026-11-30T13:00:00Z"},
        "t0": {"item": {"__typename": "Issue", "state": "CLOSED", "closedAt": "2026-11-30T12:30:00Z"},
               "b0": {"nodes": []}},
    }});
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Ended", &data.to_string())
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(ends(&b).await, [(Kind::Closed, 981, "coord".to_string())]);
}
