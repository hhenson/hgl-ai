use std::sync::Arc;

use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::Settings;
use crate::exec::Gh;
use crate::testutil::tiered_pr;

const MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NEXT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const LAST: &str = "dddddddddddddddddddddddddddddddddddddddd";
const LABELS: &str = "repos/hhenson/hgl-ai/issues/7/labels";
const TOPIC: &str = "topic";
const READY_AT: &str = "2026-11-29T18:30:01Z";
const LATER: &str = "2026-11-29T18:35:01Z";

fn settings_for_tiers() -> Settings {
    let mut s = settings();
    s.repos = vec!["hgl-ai".into()];
    s
}

fn pull(s: &Settings, head: &str, labels: &[&str]) -> String {
    let mut pr = tiered_pr(s, head, MAIN, labels);
    pr["head"]["ref"] = TOPIC.into();
    pr.to_string()
}

fn main_ref(sha: &str) -> String {
    json!({"object": {"sha": sha}}).to_string()
}

fn batch(head: &str, comment_head: &str, author: &str, at: &str) -> FakeGh {
    let snapshot = json!({"data": {
        "rateLimit": {"remaining": 4900},
        "r0": {"pullRequests": {"nodes": [{
            "number": 7, "headRefOid": head, "headRefName": TOPIC, "baseRefName": "main",
            "late": {"nodes": [{
                "author": {"login": author}, "createdAt": at,
                "body": format!("[codex] Ready: hgl-ai#7 at {comment_head}")
            }]}
        }]}}
    }});
    FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(1).to_string())
        .on(
            "closingIssuesReferences",
            r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
        )
        .on("/events?per_page=100", "[]")
        .on("query CoordinatorScan(", &snapshot.to_string())
}

fn comparison(gh: FakeGh, head: &str, file: &str) -> FakeGh {
    gh.on(
        &format!("compare/{MAIN}...{head}?per_page=1"),
        &json!({"files": [{"filename": file, "status": "modified", "additions": 1, "deletions": 0}]}).to_string(),
    )
}

fn writes(gh: &FakeGh) -> Vec<String> {
    gh.calls()
        .into_iter()
        .filter(|call| call.starts_with("api -X ") && call.contains(LABELS))
        .collect()
}

async fn run(gh: &impl Gh, s: &Settings, b: &Bus) -> crate::Result<()> {
    let options = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    coord::run(gh, s, Some(b), &options, &mut Vec::new()).await
}

#[tokio::test]
async fn ready_tiers_recompute_at_a_new_head_and_preserve_a_higher_tier() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings_for_tiers();

    let first = comparison(batch(HEAD, &HEAD[..8], "octo", READY_AT), HEAD, "README.md")
        .on("git/ref/heads/main", &main_ref(MAIN));
    let first = (0..3)
        .fold(first, |gh, _| gh.once("pulls/7", &pull(&s, HEAD, &["bug"])))
        .on("pulls/7", &pull(&s, HEAD, &["bug", "tier-1"]))
        .once(&format!("-X POST {LABELS}"), "[]");
    run(&first, &s, &b).await.unwrap();
    assert_eq!(writes(&first), [format!("api -X POST {LABELS} --input -")]);
    assert_eq!(
        first.inputs.lock().unwrap()[0].1,
        r#"{"labels":["tier-1"]}"#
    );

    let repeat = batch(HEAD, HEAD, "octo", READY_AT);
    run(&repeat, &s, &b).await.unwrap();
    assert!(!repeat.calls().iter().any(|c| c.contains("pulls/7")));

    // A new head is ignored until it has its own Ready.
    let waiting = batch(NEXT, HEAD, "octo", READY_AT);
    run(&waiting, &s, &b).await.unwrap();
    assert!(!waiting.calls().iter().any(|c| c.contains("pulls/7")));

    let new = comparison(batch(NEXT, NEXT, "octo", LATER), NEXT, "src/ordinary.rs")
        .on("git/ref/heads/main", &main_ref(MAIN));
    let new = (0..3)
        .fold(new, |gh, _| {
            gh.once("pulls/7", &pull(&s, NEXT, &["TIER-1", "bug"]))
        })
        .once("pulls/7", &pull(&s, NEXT, &["TIER-1", "tier-2", "bug"]))
        .on("pulls/7", &pull(&s, NEXT, &["tier-2", "bug"]))
        .once(&format!("-X POST {LABELS}"), "[]")
        .once(&format!("-X DELETE {LABELS}/TIER-1"), "[]");
    run(&new, &s, &b).await.unwrap();
    assert_eq!(
        writes(&new),
        [
            format!("api -X POST {LABELS} --input -"),
            format!("api -X DELETE {LABELS}/TIER-1"),
        ]
    );
    assert_eq!(new.inputs.lock().unwrap()[0].1, r#"{"labels":["tier-2"]}"#);

    let low = comparison(batch(LAST, LAST, "octo", LATER), LAST, "README.md")
        .on("git/ref/heads/main", &main_ref(MAIN))
        .on("pulls/7", &pull(&s, LAST, &["tier-2", "bug"]));
    run(&low, &s, &b).await.unwrap();
    assert!(
        low.calls()
            .iter()
            .any(|c| c.contains(&format!("compare/{MAIN}...{LAST}")))
    );
    assert!(writes(&low).is_empty());
}

#[tokio::test]
async fn ready_tiers_use_registered_split_pr_task() {
    for (issue_label, expected) in [("bug", "tier-1"), ("risk-high", "tier-3")] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        register_pr_author(&b, "hgl-ai").await;
        let mut tree = b.trees().await.unwrap().pop().unwrap();
        b.tree_del(&tree.key()).await.unwrap();
        tree.task.issue = 53;
        tree.branch = Some(TOPIC.into());
        b.tree_put(&tree).await.unwrap();
        let s = settings_for_tiers();
        let issue = json!({
            "number": 53, "labels": [{"name": issue_label}],
            "repository_url": format!("https://api.github.com/repos/{}", s.full("hgl-ai"))
        });
        let gh = comparison(batch(HEAD, HEAD, "octo", READY_AT), HEAD, "src/lib.rs")
            .on("git/ref/heads/main", &main_ref(MAIN))
            .on("issues/53", &issue.to_string());
        let gh = (0..3)
            .fold(gh, |gh, _| gh.once("pulls/7", &pull(&s, HEAD, &[])))
            .on("pulls/7", &pull(&s, HEAD, &[expected]))
            .once(&format!("-X POST {LABELS}"), "[]");
        run(&gh, &s, &b).await.unwrap();
        assert_eq!(writes(&gh), [format!("api -X POST {LABELS} --input -")]);
        assert_eq!(
            gh.inputs.lock().unwrap()[0].1,
            json!({"labels":[expected]}).to_string()
        );
    }
}

#[tokio::test]
async fn ready_tiers_refuse_a_moved_head_or_main_and_foreign_ready() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings_for_tiers();
    let foreign = batch(HEAD, HEAD, "outside", READY_AT);
    run(&foreign, &s, &b).await.unwrap();
    assert!(!foreign.calls().iter().any(|c| c.contains("pulls/7")));

    for main_moved in [false, true] {
        let current = pull(&s, HEAD, &[]);
        let gh = comparison(batch(HEAD, HEAD, "octo", READY_AT), HEAD, "README.md")
            .once("git/ref/heads/main", &main_ref(MAIN))
            .on(
                "git/ref/heads/main",
                &main_ref(if main_moved { NEXT } else { MAIN }),
            )
            .once("pulls/7", &current)
            .once("pulls/7", &current)
            .on("pulls/7", &pull(&s, NEXT, &[]));
        run(&gh, &s, &b).await.unwrap();
        assert!(gh.calls().iter().any(|c| c.contains("compare/")));
        assert!(writes(&gh).is_empty());
        assert!(b.state_get("coord.tiers").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn ready_tiers_resume_after_add_and_preserve_risk_and_other_labels() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings_for_tiers();
    let initial = pull(&s, HEAD, &["tier-1", "risk-high", "bug"]);
    let staged = pull(&s, HEAD, &["tier-1", "tier-3", "risk-high", "bug"]);
    let first = comparison(batch(HEAD, HEAD, "octo", READY_AT), HEAD, "README.md")
        .on("git/ref/heads/main", &main_ref(MAIN));
    // Simulate losing the response after GitHub applied the addition. The next run
    // observes both tier labels and completes the removal.
    let first = first.on("pulls/7", &initial).push_fail_once(
        &format!("-X POST {LABELS}"),
        "transport failure with untrusted response text\nsecret=never-print",
    );
    let err = run(&first, &s, &b).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "hgl-ai#7: could not write the Ready review tier label"
    );
    assert_eq!(writes(&first), [format!("api -X POST {LABELS} --input -")]);
    assert_eq!(
        first.inputs.lock().unwrap()[0].1,
        r#"{"labels":["tier-3"]}"#
    );
    let saved = b.state_get("coord.tiers").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&saved.value).unwrap(),
        json!({
            "7": {"head": HEAD, "at": READY_AT, "failure": {"reason": "label_write", "notified": true}},
        })
    );

    let denied = comparison(batch(HEAD, HEAD, "octo", READY_AT), HEAD, "README.md")
        .on("git/ref/heads/main", &main_ref(MAIN))
        .on("pulls/7", &initial)
        .push_fail_once(
            &format!("-X POST {LABELS}"),
            "Resource not accessible by personal access token (HTTP 403)",
        );
    assert!(run(&denied, &s, &b).await.is_err());
    let ignored = comparison(batch(HEAD, HEAD, "octo", READY_AT), HEAD, "README.md")
        .on("git/ref/heads/main", &main_ref(MAIN))
        .on("pulls/7", &initial)
        .on(&format!("-X POST {LABELS}"), "[]");
    assert!(matches!(
        run(&ignored, &s, &b).await,
        Err(Error::ReadyTierWrite { .. })
    ));
    assert_eq!(writes(&ignored).len(), 3);
    assert_eq!(
        b.state_get("coord.tiers").await.unwrap().unwrap().revision,
        saved.revision
    );
    let notes = b
        .read_notes(std::slice::from_ref(&s.controller), 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    let note = &notes[0].note;
    assert_eq!(note.sender, s.coord_seat);
    assert_eq!(note.head.as_deref(), Some(HEAD));
    assert_eq!(note.issue, 7);
    assert!(
        note.body
            .contains("could not write the Ready review tier label")
    );
    assert!(!note.body.contains("secret=never-print"));

    let retry = comparison(batch(HEAD, HEAD, "octo", READY_AT), HEAD, "README.md")
        .on("git/ref/heads/main", &main_ref(MAIN));
    let retry = (0..3)
        .fold(retry, |gh, _| gh.once("pulls/7", &staged))
        .on("pulls/7", &pull(&s, HEAD, &["tier-3", "risk-high", "bug"]))
        .once(&format!("-X DELETE {LABELS}/tier-1"), "[]");
    run(&retry, &s, &b).await.unwrap();
    assert_eq!(writes(&retry), [format!("api -X DELETE {LABELS}/tier-1")]);
    let applied = b.state_get("coord.tiers").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&applied.value).unwrap(),
        json!({
            "7": {"head": HEAD, "at": READY_AT},
        })
    );
}

#[tokio::test]
async fn ready_tier_alerts_recover_before_and_after_publish() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings_for_tiers();
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
    let mut config = stream.cached_info().config.clone();
    config.duplicate_window = Duration::from_millis(100);
    js.update_stream(&config).await.unwrap();
    let pending = json!({"head": HEAD, "at": READY_AT, "failure": {"reason": "label_write", "notified": false}});
    let record = json!({"7": pending, "8": pending, "9": {"head": HEAD, "at": READY_AT}});
    let revision = b
        .state_update("coord.tiers", &record.to_string(), 0)
        .await
        .unwrap();
    // Stop after saving both failures and publishing #8's alert, before marking it sent.
    let mut note = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "prior alert",
    );
    note.repo = Some("hgl-ai".into());
    note.issue = 8;
    note.head = Some(HEAD.into());
    b.send_with_id(&note, &format!("coord-tier/{revision}/8"))
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(250)).await;
    let restarted = Bus::connect_url(&h.url, None).await.unwrap();
    let no_ready = batch(NEXT, HEAD, "octo", READY_AT);
    run(&no_ready, &s, &restarted).await.unwrap();
    let notes = restarted
        .read_notes(std::slice::from_ref(&s.controller), 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        notes.iter().map(|n| n.note.issue).collect::<Vec<_>>(),
        [8, 7]
    );
    assert_eq!(
        restarted
            .state_get("coord.tiers")
            .await
            .unwrap()
            .unwrap()
            .value,
        "{}"
    );
    assert!(writes(&no_ready).is_empty());
}

#[tokio::test]
async fn ready_tiers_serialize_two_coordinator_runs() {
    let Some(h) = hub() else { return };
    let (b, other_bus) = (bus(&h).await, bus(&h).await);
    let s = settings_for_tiers();
    let first = comparison(batch(HEAD, HEAD, "octo", READY_AT), HEAD, "README.md")
        .on("git/ref/heads/main", &main_ref(MAIN));
    let first = (0..3)
        .fold(first, |gh, _| gh.once("pulls/7", &pull(&s, HEAD, &[])))
        .on("pulls/7", &pull(&s, HEAD, &["tier-1"]))
        .once(&format!("-X POST {LABELS}"), "[]");
    let (read, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let first = Before::new(first, "compare/", {
        let (read, resume) = (read.clone(), resume.clone());
        async move {
            read.notify_one();
            resume.notified().await;
        }
    });
    let second = batch(HEAD, HEAD, "octo", READY_AT);
    let (one, two) = tokio::join!(run(&first, &s, &b), async {
        read.notified().await;
        let result = run(&second, &s, &other_bus).await;
        resume.notify_one();
        result
    });
    one.unwrap();
    two.unwrap();
    assert_eq!(
        writes(&first.gh),
        [format!("api -X POST {LABELS} --input -")]
    );
    assert!(!second.calls().iter().any(|c| c.contains("pulls/7")));
}
