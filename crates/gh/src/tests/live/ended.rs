//! hgl-ai#538 (PROTO-25): a task whose recorded pull request merged at its recorded head
//! outside `gh land` gets the `landed` note to `all`, fenced by its assignment, once.

use hgl_ai_proto::{TaskKey, TreeRecord};
use serde_json::{Value, json};

use super::*;
use crate::coord::ended::{self, KEY_ENDED};
use crate::table::PrInfo;

const HEAD: &str = "1111111111111111111111111111111111111111";

fn tree(issue: u64, review: bool, seat: &str, assign_seq: Option<u64>, seq: u64) -> TreeRecord {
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
        seq: Some(seq),
        handoff_seq: None,
        assign_seq,
    }
}

/// Pull request 12 at `HEAD` with a standing `Ready` naming issue 980.
fn ready_12() -> PrInfo {
    PrInfo {
        risk_high: false,
        row: crate::table::Row {
            repo: "alpha".into(),
            number: 12,
            head: HEAD.into(),
            draft: false,
            bot: crate::bot::BotState::Clean,
            unresolved: 0,
            checks: crate::table::Checks::Pass,
            updated: "20261130T110000Z".into(),
            detail: Default::default(),
        },
        branch: "codex/q980-fix".into(),
        base: "main".into(),
        note: None,
        ready_at: Some("2026-11-30T11:00:00Z".into()),
        ready_cleared: None,
        ready_task: Some(980),
        url: String::new(),
        review_url: None,
    }
}

const RATE: &str = r#"{"cost": 1, "remaining": 4900, "resetAt": "2026-11-30T13:00:00Z"}"#;

fn pr_12(state: &str) -> Value {
    json!({"number": 12, "state": state,
        "mergedAt": if state == "MERGED" { json!("2026-11-30T12:00:00Z") } else { Value::Null },
        "headRefOid": HEAD,
        "mergeCommit": if state == "MERGED" { json!({"oid": MERGE}) } else { Value::Null }})
}

fn github(pr: Value) -> FakeGh {
    let data = json!({"data": {
        "rateLimit": serde_json::from_str::<Value>(RATE).unwrap(),
        "p0": {"pullRequest": pr},
    }});
    FakeGh::default().on("query Ended", &data.to_string())
}

fn alpha() -> crate::Settings {
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s
}

/// A note of `kind` about `alpha#issue` from `from` to `to`; its stream sequence.
async fn send(b: &Bus, kind: Kind, from: &str, to: &Seat, issue: u64, head: Option<&str>) -> u64 {
    let mut n = Note::new(
        Seat::new(from).unwrap(),
        to.clone(),
        kind,
        format!("{kind}"),
    );
    n.repo = Some("alpha".into());
    n.issue = issue;
    n.head = head.map(str::to_string);
    b.send(&n).await.unwrap().seq
}

async fn ends(b: &Bus) -> Vec<(Kind, u64, Option<u64>)> {
    b.read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.note.kind.ends_task())
        .map(|n| (n.note.kind, n.note.issue, n.note.assign_seq))
        .collect()
}

/// The assignment of issue 980, its `ready` at `HEAD` after it, and its trees (w1's, and
/// r1's review tree of pull request 12). Returns the assignment's and the review's
/// sequences.
async fn assigned_and_ready(b: &Bus, s: &crate::Settings) -> (u64, u64) {
    let a = send(
        b,
        Kind::Assign,
        "controller",
        &Seat::new("w1").unwrap(),
        980,
        None,
    )
    .await;
    send(b, Kind::Ready, "w1", &s.controller, 980, Some(HEAD)).await;
    let r = send(
        b,
        Kind::Review,
        "controller",
        &Seat::new("r1").unwrap(),
        12,
        Some(HEAD),
    )
    .await;
    b.tree_put(&tree(980, false, "w1", Some(a), a))
        .await
        .unwrap();
    b.tree_put(&tree(12, true, "r1", None, r)).await.unwrap();
    (a, r)
}

#[tokio::test]
async fn a_ui_merge_of_the_recorded_pull_request_lands_the_task_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    let (a, r) = assigned_and_ready(&b, &s).await;
    let gh = github(pr_12("MERGED"));
    ended::round(&gh, &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    let call = gh.calls().pop().unwrap();
    assert!(call.contains("pullRequest(number: 12)"), "{call}");
    assert!(!call.contains("headRefName"), "never by branch: {call}");
    let want = vec![(Kind::Landed, 980, Some(a)), (Kind::Landed, 12, Some(r))];
    assert_eq!(ends(&b).await, want);
    let rec: Value =
        serde_json::from_str(&b.state_get(KEY_ENDED).await.unwrap().unwrap().value).unwrap();
    assert_eq!(rec["recorded"]["alpha#980"][0]["pr"], json!(12), "{rec}");
    assert!(
        rec["sent"][format!("alpha#980@{a}")]["seq"].is_u64(),
        "{rec}"
    );
    // The next round, the trees not yet removed: nothing new.
    ended::round(&gh, &s, &b, None).await.unwrap();
    assert_eq!(ends(&b).await, want);
}

/// Controller direction on #561: closed unmerged, or still open, is never an end.
#[tokio::test]
async fn a_closed_or_open_pull_request_ends_nothing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    assigned_and_ready(&b, &s).await;
    for state in ["CLOSED", "OPEN"] {
        ended::round(&github(pr_12(state)), &s, &b, Some(&[ready_12()]))
            .await
            .unwrap();
    }
    assert!(ends(&b).await.is_empty());
}

/// Review 6123389694 (P1): a standing `Ready` from before the task's assignment is not that
/// assignment's evidence: nothing is recorded, nothing ends.
#[tokio::test]
async fn a_ready_from_before_the_assignment_proves_nothing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    send(&b, Kind::Ready, "w1", &s.controller, 980, Some(HEAD)).await;
    let a = send(
        &b,
        Kind::Assign,
        "controller",
        &Seat::new("w1").unwrap(),
        980,
        None,
    )
    .await;
    b.tree_put(&tree(980, false, "w1", Some(a), a))
        .await
        .unwrap();
    ended::round(&github(pr_12("MERGED")), &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    assert!(ends(&b).await.is_empty());
    let rec = b.state_get(KEY_ENDED).await.unwrap().map(|e| e.value);
    assert!(
        rec.as_deref().is_none_or(|r| !r.contains("\"pr\"")),
        "{rec:?}"
    );
}

/// Rule 5, review 6123430846 (P1): a round stopped after publishing, before recording: the
/// restart finds the end on the stream by its message id and records it, sending nothing
/// again (after the duplicate window too). One stopped before publishing whose task has
/// since been reassigned drops it.
#[tokio::test]
async fn a_pending_end_is_reconciled_with_the_stream_or_dropped() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    let (a, _) = assigned_and_ready(&b, &s).await;
    ended::round(&github(pr_12("MERGED")), &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    let published: Vec<_> = b
        .read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(published.len(), 2);
    // The record as it was between the publish and its write.
    let e = b.state_get(KEY_ENDED).await.unwrap().unwrap();
    let mut rec: Value = serde_json::from_str(&e.value).unwrap();
    rec["sent"] = json!({});
    rec["pending"] = json!(published.iter().map(|n| &n.note).collect::<Vec<_>>());
    b.state_update(KEY_ENDED, &rec.to_string(), e.revision)
        .await
        .unwrap();
    ended::round(&FakeGh::default(), &s, &b, None)
        .await
        .unwrap();
    assert_eq!(ends(&b).await.len(), 2, "not sent again");
    let rec: Value =
        serde_json::from_str(&b.state_get(KEY_ENDED).await.unwrap().unwrap().value).unwrap();
    assert_eq!(
        rec["sent"][format!("alpha#980@{a}")]["seq"],
        json!(published[0].seq),
        "{rec}"
    );
    // A pending end of assignment `a`; the task reassigned since (the registry says so).
    let e = b.state_get(KEY_ENDED).await.unwrap().unwrap();
    let mut rec: Value = serde_json::from_str(&e.value).unwrap();
    let mut stale = published[0].note.clone();
    stale.created_at = "20261130T130000Z".into();
    rec["sent"] = json!({});
    rec["pending"] = json!([stale]);
    b.state_update(KEY_ENDED, &rec.to_string(), e.revision)
        .await
        .unwrap();
    b.tree_put(&tree(980, false, "w1", Some(a + 50), a))
        .await
        .unwrap();
    ended::round(&github(pr_12("MERGED")), &s, &b, None)
        .await
        .unwrap();
    assert_eq!(ends(&b).await.len(), 2, "the superseded end dropped");
    let rec: Value =
        serde_json::from_str(&b.state_get(KEY_ENDED).await.unwrap().unwrap().value).unwrap();
    assert!(rec.get("pending").is_none(), "{rec}");
}

/// Rule 4: a landing in flight for the recorded pull request, or one `landed.log` has,
/// is `gh land`'s.
#[tokio::test]
async fn a_landing_in_flight_is_left_to_gh_land() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    assigned_and_ready(&b, &s).await;
    crate::progress::put_for_test(&b, "alpha", 12, &crate::progress::Progress::intent(HEAD))
        .await
        .unwrap();
    let gh = github(pr_12("MERGED"));
    ended::round(&gh, &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    assert!(ends(&b).await.is_empty(), "the landing is in flight");
    crate::progress::delete_for_test(&b, "alpha", 12)
        .await
        .unwrap();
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
    ended::round(&gh, &s, &b, None).await.unwrap();
    assert!(ends(&b).await.is_empty(), "landed by gh land");
}

/// A tree whose assignment is unknown (neither `assign_seq` nor `seq`) leaves its task
/// without a fence: nothing ends (review 6123430846: legacy trees).
#[tokio::test]
async fn a_task_without_a_fence_is_left_alone() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    assigned_and_ready(&b, &s).await;
    let mut unknown = tree(980, false, "w9", None, 1);
    unknown.seq = None;
    b.tree_put(&unknown).await.unwrap();
    ended::round(&github(pr_12("MERGED")), &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    assert!(
        !ends(&b).await.iter().any(|(_, issue, _)| *issue == 980),
        "{:?}",
        ends(&b).await
    );
}

#[tokio::test]
async fn the_coordinator_round_sends_the_ends() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let a = send(
        &b,
        Kind::Assign,
        "controller",
        &Seat::new("w1").unwrap(),
        980,
        None,
    )
    .await;
    b.tree_put(&tree(980, false, "w1", Some(a), a))
        .await
        .unwrap();
    // Recorded by an earlier round.
    let rec = json!({"recorded": {"alpha#980": [{"pr": 12, "head": HEAD, "assign_seq": a}]}});
    b.state_update(KEY_ENDED, &rec.to_string(), 0)
        .await
        .unwrap();
    let data = json!({"data": {
        "rateLimit": serde_json::from_str::<Value>(RATE).unwrap(),
        "p0": {"pullRequest": pr_12("MERGED")},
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
    assert_eq!(ends(&b).await, [(Kind::Landed, 980, Some(a))]);
}
