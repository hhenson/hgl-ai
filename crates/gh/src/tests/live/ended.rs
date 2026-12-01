//! hgl-ai#538: a pull request merged in the GitHub UI, or an issue closed, ends its task:
//! the coordinator sends the `landed` or `closed` note to `all`, once.

use hgl_ai_proto::{TaskKey, TreeRecord};
use serde_json::{Value, json};

use super::*;
use crate::coord::ended::{self, KEY_ENDED};

const HEAD: &str = "1111111111111111111111111111111111111111";
const FULL: &str = "hhenson/alpha";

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

const RATE: &str = r#"{"cost": 1, "remaining": 4900, "resetAt": "2026-11-30T13:00:00Z"}"#;

fn issue(state: &str, closed: Option<&str>) -> Value {
    json!({"__typename": "Issue", "state": state, "closedAt": closed})
}

/// One task's answer with one branch: its open count and closed pull requests.
fn answer(item: Value, open: u64, closed: &[Value]) -> Value {
    json!({"item": item, "o0": {"totalCount": open},
           "d0": {"totalCount": closed.len(), "nodes": closed}})
}

fn merged_12() -> Value {
    json!({"number": 12, "state": "MERGED",
        "mergedAt": "2026-11-30T12:00:00Z", "closedAt": "2026-11-30T12:00:00Z",
        "headRefOid": HEAD, "mergeCommit": {"oid": MERGE},
        "headRepository": {"nameWithOwner": FULL}})
}

fn gh_answering(tasks: Vec<Value>) -> FakeGh {
    let mut data = json!({"rateLimit": serde_json::from_str::<Value>(RATE).unwrap()});
    for (i, t) in tasks.into_iter().enumerate() {
        data[format!("t{i}")] = t;
    }
    FakeGh::default().on("query Ended", &json!({ "data": data }).to_string())
}

/// Review tree 12 of pull request 12, merged in the UI; issue 980, closed by it; issue 981
/// closed without a pull request; issue 982 still open with an open pull request.
fn github() -> FakeGh {
    let mut pr = merged_12();
    pr["__typename"] = json!("PullRequest");
    gh_answering(vec![
        json!({ "item": pr }),
        answer(
            issue("CLOSED", Some("2026-11-30T12:00:05Z")),
            0,
            &[merged_12()],
        ),
        answer(issue("CLOSED", Some("2026-11-30T12:30:00Z")), 0, &[]),
        answer(issue("OPEN", None), 1, &[]),
    ])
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
    let gh = gh_answering(vec![answer(issue("OPEN", None), 1, &[])]);
    ended::round(&gh, &s, &b).await.unwrap();
    assert_eq!(ends(&b).await, want);
    let left = b.state_get(KEY_ENDED).await.unwrap().unwrap().value;
    let left: Value = serde_json::from_str(&left).unwrap();
    assert_eq!(left["sent"], json!({}), "{left}");
}

/// Review 6122762587: a landing `gh land` has in flight (its record written, its line not
/// yet in `landed.log`) is its to announce; the coordinator sends nothing for it.
#[tokio::test]
async fn a_landing_in_flight_is_left_to_gh_land() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    b.tree_put(&tree(12, true, "r1")).await.unwrap();
    b.tree_put(&tree(980, false, "w1")).await.unwrap();
    let mut record = crate::progress::Progress::intent(HEAD);
    record.task = Some(980);
    crate::progress::put_for_test(&b, "alpha", 12, &record)
        .await
        .unwrap();
    let mut pr = merged_12();
    pr["__typename"] = json!("PullRequest");
    let gh = gh_answering(vec![
        json!({ "item": pr }),
        answer(
            issue("CLOSED", Some("2026-11-30T12:00:05Z")),
            0,
            &[merged_12()],
        ),
    ]);
    ended::round(&gh, &s, &b).await.unwrap();
    assert!(ends(&b).await.is_empty());
    // The landing done: its record gone, its line logged. Still `gh land`'s.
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
    ended::round(&gh, &s, &b).await.unwrap();
    assert!(ends(&b).await.is_empty());
}

/// Issue 983 open, its branch's only pull request closed before the last note, none open,
/// no note for ten days: idle.
fn idle_github() -> FakeGh {
    let closed = json!({"number": 15, "state": "CLOSED", "closedAt": "2026-11-01T00:00:00Z",
        "mergedAt": null, "headRefOid": HEAD, "headRepository": {"nameWithOwner": FULL}});
    gh_answering(vec![answer(issue("OPEN", None), 0, &[closed])])
}

async fn idle_task(b: &Bus) {
    let mut t = tree(983, false, "w4");
    t.created_at = "20261001T000000Z".into();
    b.tree_put(&t).await.unwrap();
    // The last note about it, ten days before the pass.
    store::put_latest(
        b,
        state::KEY_TASKS,
        "alpha\t983\tsendback\tcontroller\tw4\t20261120T120000Z\n",
    )
    .await
    .unwrap();
}

fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .unwrap()
        .and_utc()
}

async fn controller_notes(b: &Bus, s: &crate::Settings) -> Vec<String> {
    b.read_notes(std::slice::from_ref(&s.controller), 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.note.body)
        .collect()
}

#[tokio::test]
async fn the_reclaim_dry_run_lists_idle_tasks_daily() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = alpha();
    assert_eq!(s.reclaim, hgl_ai_config::Reclaim::DryRun, "the default");
    idle_task(&b).await;
    let gh = idle_github();
    ended::round_at(&gh, &s, &b, at("20261130T120000Z"))
        .await
        .unwrap();
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with("[coord] Reclaim (dry run): 1 idle tasks"),
        "{}",
        notes[0]
    );
    assert!(notes[0].contains("- alpha#983: no note for 10d, no open pull request"));
    assert!(ends(&b).await.is_empty(), "a dry run ends nothing");
    // Later the same day: no second pass.
    ended::round_at(&gh, &s, &b, at("20261130T180000Z"))
        .await
        .unwrap();
    assert_eq!(controller_notes(&b, &s).await.len(), 1);
    ended::round_at(&gh, &s, &b, at("20261201T120000Z"))
        .await
        .unwrap();
    assert_eq!(controller_notes(&b, &s).await.len(), 2, "the next day");
}

#[tokio::test]
async fn the_reclaim_pass_closes_idle_tasks_when_on() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = alpha();
    s.reclaim = hgl_ai_config::Reclaim::On;
    idle_task(&b).await;
    let gh = idle_github();
    // Ten days quiet, eleven asked: kept.
    let mut short = s.clone();
    short.reclaim_idle = Duration::from_secs(11 * 86_400);
    ended::round_at(&gh, &short, &b, at("20261130T120000Z"))
        .await
        .unwrap();
    assert!(ends(&b).await.is_empty());
    ended::round_at(&gh, &s, &b, at("20261201T130000Z"))
        .await
        .unwrap();
    assert_eq!(ends(&b).await, [(Kind::Closed, 983, "coord".to_string())]);
    let n = b
        .read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .note;
    assert!(
        n.body
            .starts_with("[coord] Closed: alpha#983: reclaimed, no note for 11d"),
        "{}",
        n.body
    );
    // The next day, its trees still there (a host down): not reclaimed again.
    ended::round_at(&gh, &s, &b, at("20261202T140000Z"))
        .await
        .unwrap();
    assert_eq!(ends(&b).await.len(), 1);
    // Off: no pass at all.
    s.reclaim = hgl_ai_config::Reclaim::Off;
    ended::round_at(&gh, &s, &b, at("20261204T130000Z"))
        .await
        .unwrap();
    assert_eq!(ends(&b).await.len(), 1);
    assert!(controller_notes(&b, &s).await.is_empty());
}

/// Review 6122762587, P1: a pass stopped after recording its notes (before or after
/// sending them) sends each once on restart: the same notes, which the hub drops when sent
/// already; no second pass makes a new one.
#[tokio::test]
async fn a_reclaim_pass_stopped_between_its_writes_sends_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = alpha();
    s.reclaim = hgl_ai_config::Reclaim::On;
    idle_task(&b).await;
    let gh = idle_github();
    ended::round_at(&gh, &s, &b, at("20261201T130000Z"))
        .await
        .unwrap();
    assert_eq!(ends(&b).await.len(), 1);
    let sent = b
        .read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .note;
    // Stopped after the send, before the record was cleared: the record as the pass wrote it.
    let e = b.state_get(KEY_ENDED).await.unwrap().unwrap();
    let mut rec: Value = serde_json::from_str(&e.value).unwrap();
    rec["sent"] = json!({});
    rec["pending"] = json!([sent]);
    b.state_update(KEY_ENDED, &rec.to_string(), e.revision)
        .await
        .unwrap();
    // A restart a second later.
    ended::round_at(&gh, &s, &b, at("20261201T130001Z"))
        .await
        .unwrap();
    assert_eq!(ends(&b).await.len(), 1, "the hub dropped the copy");
    let after: Value =
        serde_json::from_str(&b.state_get(KEY_ENDED).await.unwrap().unwrap().value).unwrap();
    assert!(after.get("pending").is_none(), "{after}");
    assert_eq!(after["sent"]["alpha#983"], json!("20261201T130000Z"));
    // Another restart: no new pass, no new note.
    ended::round_at(&gh, &s, &b, at("20261201T130002Z"))
        .await
        .unwrap();
    assert_eq!(ends(&b).await.len(), 1);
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
        "rateLimit": serde_json::from_str::<Value>(RATE).unwrap(),
        "t0": answer(issue("CLOSED", Some("2026-11-30T12:30:00Z")), 0, &[]),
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
