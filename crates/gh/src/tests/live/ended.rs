//! hgl-ai#538 (PROTO-25): a task generation whose recorded pull request merged or closed
//! outside `gh land`, or whose issue closed, gets the `landed` or `closed` note to `all`,
//! naming its generation, once.

use hgl_ai_proto::{TaskKey, TreeRecord};
use serde_json::{Value, json};

use super::*;
use crate::coord::ended::{self, KEY_ENDED};
use crate::table::PrInfo;

const HEAD: &str = "1111111111111111111111111111111111111111";

fn tree(issue: u64, review: bool, seat: &str, generation: u64) -> TreeRecord {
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
        seq: Some(generation),
        handoff_seq: None,
        generation: Some(generation),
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

fn issue(state: &str, closed: Option<&str>) -> Value {
    json!({"__typename": "Issue", "state": state, "closedAt": closed})
}

fn merged_12() -> Value {
    json!({"number": 12, "state": "MERGED",
        "mergedAt": "2026-11-30T12:00:00Z", "closedAt": "2026-11-30T12:00:00Z",
        "headRefOid": HEAD, "mergeCommit": {"oid": MERGE}})
}

fn gh_answering(tasks: Vec<Value>) -> FakeGh {
    let mut data = json!({"rateLimit": serde_json::from_str::<Value>(RATE).unwrap()});
    for (i, t) in tasks.into_iter().enumerate() {
        data[format!("t{i}")] = t;
    }
    FakeGh::default().on("query Ended", &json!({ "data": data }).to_string())
}

/// In generation order (`repo#number@generation`): review tree 12 of pull request 12,
/// merged in the UI; issue 980, whose recorded pull request is 12; issue 981 closed
/// without one; issue 982 open.
fn github() -> FakeGh {
    let mut pr = merged_12();
    pr["__typename"] = json!("PullRequest");
    gh_answering(vec![
        json!({ "item": pr }),
        json!({"item": issue("OPEN", None), "pr": merged_12()}),
        json!({"item": issue("CLOSED", Some("2026-11-30T12:30:00Z"))}),
        json!({"item": issue("OPEN", None)}),
    ])
}

fn alpha() -> crate::Settings {
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s
}

async fn ends(b: &Bus) -> Vec<(Kind, u64, Option<u64>)> {
    b.read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.note.kind.ends_task())
        .map(|n| (n.note.kind, n.note.issue, n.note.generation))
        .collect()
}

async fn put_trees(b: &Bus) {
    for t in [
        tree(12, true, "r1", 41),
        tree(980, false, "w1", 40),
        tree(981, false, "w2", 50),
        tree(982, false, "w3", 60),
    ] {
        b.tree_put(&t).await.unwrap();
    }
}

#[tokio::test]
async fn a_ui_merge_and_a_closed_issue_end_their_generations_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    put_trees(&b).await;
    let gh = github();
    ended::round(&gh, &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    let call = gh.calls().pop().unwrap();
    assert!(call.contains("pr: pullRequest(number: 12)"), "{call}");
    assert!(!call.contains("headRefName"), "never by branch: {call}");
    let want = vec![
        (Kind::Landed, 12, Some(41)),
        (Kind::Landed, 980, Some(40)),
        (Kind::Closed, 981, Some(50)),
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
    let rec: Value =
        serde_json::from_str(&b.state_get(KEY_ENDED).await.unwrap().unwrap().value).unwrap();
    assert_eq!(
        rec["sent"]["alpha#980@40"]["seq"],
        json!(landed.seq),
        "{rec}"
    );
    assert_eq!(rec["recorded"]["alpha#980@40"]["pr"], json!(12));

    // The next round, the trees not yet removed: nothing new, and no PR read (the
    // recorded pull request stays recorded without a Ready this round).
    ended::round(&gh, &s, &b, None).await.unwrap();
    assert_eq!(ends(&b).await, want);

    // Trees removed: their records are forgotten.
    for t in [
        tree(12, true, "r1", 41),
        tree(980, false, "w1", 40),
        tree(981, false, "w2", 50),
    ] {
        b.tree_del(&t.key()).await.unwrap();
    }
    let gh = gh_answering(vec![json!({"item": issue("OPEN", None)})]);
    ended::round(&gh, &s, &b, None).await.unwrap();
    assert_eq!(ends(&b).await, want);
    let rec: Value =
        serde_json::from_str(&b.state_get(KEY_ENDED).await.unwrap().unwrap().value).unwrap();
    assert_eq!(rec["sent"], json!({}), "{rec}");
    assert_eq!(rec["recorded"], json!({}), "{rec}");
}

/// Rule 5 (PC-10): a round stopped after publishing, before recording the sequence: the
/// restart publishes the recorded notes as they are (the hub drops the copies), then
/// records them; a round stopped before publishing publishes them once.
#[tokio::test]
async fn an_end_recorded_before_a_stop_is_published_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    put_trees(&b).await;
    ended::round(&github(), &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    let sent: Vec<Note> = b
        .read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.note)
        .collect();
    assert_eq!(sent.len(), 3);
    // The record as it was between the publish and its write.
    let e = b.state_get(KEY_ENDED).await.unwrap().unwrap();
    let mut rec: Value = serde_json::from_str(&e.value).unwrap();
    rec["sent"] = json!({});
    rec["pending"] = json!(sent);
    b.state_update(KEY_ENDED, &rec.to_string(), e.revision)
        .await
        .unwrap();
    // The restart: GitHub no longer asked about what is pending.
    let gh = gh_answering(vec![]);
    ended::round(&gh, &s, &b, None).await.unwrap();
    assert_eq!(ends(&b).await.len(), 3, "the hub dropped the copies");
    let rec: Value =
        serde_json::from_str(&b.state_get(KEY_ENDED).await.unwrap().unwrap().value).unwrap();
    assert!(rec.get("pending").is_none(), "{rec}");
    assert_eq!(rec["sent"].as_object().unwrap().len(), 3, "{rec}");
}

/// Rule 4 (review 6123144403, P2): a landing in flight whose intent names the task (and the
/// pull request) is `gh land`'s; after it, `landed.log` keeps it so.
#[tokio::test]
async fn a_landing_in_flight_is_left_to_gh_land() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    b.tree_put(&tree(980, false, "w1", 40)).await.unwrap();
    let mut record = crate::progress::Progress::intent(HEAD);
    record.task = Some(980);
    // The landing's pull request is another than the one recorded for the task.
    crate::progress::put_for_test(&b, "alpha", 77, &record)
        .await
        .unwrap();
    let gh = gh_answering(vec![
        json!({"item": issue("CLOSED", Some("2026-11-30T12:00:05Z")), "pr": merged_12()}),
    ]);
    ended::round(&gh, &s, &b, Some(&[ready_12()]))
        .await
        .unwrap();
    assert!(ends(&b).await.is_empty(), "the task's landing is in flight");
    crate::progress::delete_for_test(&b, "alpha", 77)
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
    assert!(
        ends(&b).await.is_empty(),
        "the recorded PR landed by gh land"
    );
}

#[tokio::test]
async fn the_coordinator_round_sends_the_ends() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    b.tree_put(&tree(981, false, "w2", 50)).await.unwrap();
    let data = json!({"data": {
        "rateLimit": serde_json::from_str::<Value>(RATE).unwrap(),
        "t0": {"item": issue("CLOSED", Some("2026-11-30T12:30:00Z"))},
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
    assert_eq!(ends(&b).await, [(Kind::Closed, 981, Some(50))]);
}
