use super::*;
use crate::buildwatch::run;
use hgl_ai_proto::build::{BuildStatus, NotRunCause, StepStatus, StepSummary, Summary};
use serde_json::json;

const MAIN: &str = "2222222222222222222222222222222222222222";
const FIRST: &str = "20261129-090948-b4dfc5";
const SECOND: &str = "20261129-090957-b1438f";

fn build(id: &str, head: &str, status: BuildStatus, dirty: bool) -> Summary {
    serde_json::from_value(json!({
        "v":1, "id":id, "repo":"alpha", "head":head, "dirty":dirty,
        "host":"builder", "platform":"linux", "executor":"local", "status":status,
        "started_at":"20261129T090948Z", "steps":[], "log_dir":"",
        "reason":"sensitive log content", "requester":"untrusted\nrequester"
    }))
    .unwrap()
}

async fn put(b: &Bus, s: &Summary) {
    hgl_ai_build::store::run_put(b, s).await.unwrap();
}

fn github(author: &str, ready_at: &str, current: &str) -> FakeGh {
    github_reads(author, ready_at, pr(HEAD), pr(current))
}

fn pr(head: &str) -> serde_json::Value {
    json!({"state":"open","draft":false,"number":7,"head":{"sha":head},"title":"private title"})
}

fn github_reads(
    author: &str,
    ready_at: &str,
    listed: serde_json::Value,
    current: serde_json::Value,
) -> FakeGh {
    FakeGh::default()
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":MAIN}}).to_string(),
        )
        .on("pulls?state=open", &json!([listed]).to_string())
        .on(
            "issues/7/comments",
            &json!([{
                "user":{"login":author}, "created_at":ready_at,
                "body":format!("[codex] Ready: alpha#7 at {HEAD}\nprivate body")
            }])
            .to_string(),
        )
        .on("pulls/7", &current.to_string())
}

async fn notes(b: &Bus) -> Vec<hgl_ai_bus::StreamNote> {
    b.read_notes(&[Seat::new("triage").unwrap()], 1, 20, Duration::ZERO)
        .await
        .unwrap()
}

#[tokio::test]
async fn issue_94_dirty_clippy_failure_and_pass_never_wake_triage() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let gh = FakeGh::default();
    let head = "49b55e4932cd052c3fb830a953b034112fd01d85";
    run(&gh, &s, &b, None).await.unwrap();
    put(&b, &build(FIRST, head, BuildStatus::Fail, true)).await;
    run(&gh, &s, &b, None).await.unwrap();
    put(&b, &build(SECOND, head, BuildStatus::Pass, true)).await;
    run(&gh, &s, &b, None).await.unwrap();
    assert!(gh.calls().is_empty());
    assert!(notes(&b).await.is_empty());
}

#[tokio::test]
async fn main_and_exact_ready_failures_are_batched_once_across_racing_ticks() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let gh = github("octo", "2026-11-29T09:00:00Z", HEAD);
    put(&b, &build(FIRST, MAIN, BuildStatus::Running, false)).await;
    run(&gh, &s, &b, None).await.unwrap();
    put(&b, &build(SECOND, HEAD, BuildStatus::NotRun, false)).await;
    put(&b, &build(FIRST, MAIN, BuildStatus::Fail, false)).await;
    let (one, two) = tokio::join!(run(&gh, &s, &b, None), run(&gh, &s, &b, None));
    one.unwrap();
    two.unwrap();
    run(&gh, &s, &b, None).await.unwrap();
    let sent = notes(&b).await;
    assert_eq!(sent.len(), 1);
    let body = &sent[0].note.body;
    assert!(body.contains(&format!("{FIRST} alpha {MAIN} linux fail")));
    assert!(body.contains(&format!("{SECOND} alpha {HEAD} linux not-run")));
    for private in ["private", "sensitive", "requester"] {
        assert!(!body.contains(private));
    }
}

#[tokio::test]
async fn stale_foreign_and_pre_ready_failures_are_silent() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let early = "2026-11-29T09:00:00Z";
    let cases = [
        github("octo", early, MAIN), // Intervening push after reading the list.
        github("stranger", early, HEAD),
        github("octo", "2026-11-29T09:10:00Z", HEAD),
    ];
    for (i, gh) in cases.iter().enumerate() {
        let id = format!("20261129-090948-{i:06x}");
        put(&b, &build(&id, HEAD, BuildStatus::Fail, false)).await;
        run(gh, &s, &b, Some("20261129-080000-000000"))
            .await
            .unwrap();
    }
    assert!(notes(&b).await.is_empty());
}

#[tokio::test]
async fn a_pr_must_be_non_draft_on_both_reads() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let mut draft = pr(HEAD);
    draft["draft"] = json!(true);
    let mut unknown = pr(HEAD);
    unknown.as_object_mut().unwrap().remove("draft");
    for (i, (listed, current)) in [
        (draft.clone(), pr(HEAD)),
        (pr(HEAD), draft),
        (unknown.clone(), pr(HEAD)),
        (pr(HEAD), unknown),
    ]
    .into_iter()
    .enumerate()
    {
        let gh = github_reads("octo", "2026-11-29T09:00:00Z", listed, current);
        put(
            &b,
            &build(
                &format!("20261129-090948-{i:06x}"),
                HEAD,
                BuildStatus::Fail,
                false,
            ),
        )
        .await;
        run(&gh, &s, &b, Some("20261129-080000-000000"))
            .await
            .unwrap();
        assert!(notes(&b).await.is_empty());
    }
}

#[tokio::test]
async fn ready_authors_use_github_login_including_the_app_suffix() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.note_authors = vec!["Octo".into(), String::new()];
    for (id, author) in [(FIRST, ""), (SECOND, "octo[bot]")] {
        put(&b, &build(id, HEAD, BuildStatus::Fail, false)).await;
        run(
            &github(author, "2026-11-29T09:00:00Z", HEAD),
            &s,
            &b,
            Some("20261129-080000-000000"),
        )
        .await
        .unwrap();
    }
    let sent = notes(&b).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].note.body.contains(SECOND));
    assert!(!sent[0].note.body.contains(FIRST));
}

#[tokio::test]
async fn pending_build_watch_recovers_before_and_after_publish() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let unavailable = FakeGh::default().fail("git/ref", "secret upstream error");
    for (id, already_sent) in [(FIRST, false), (SECOND, true)] {
        let note = Note::new(
            s.controller.clone(),
            Seat::new("triage").unwrap(),
            Kind::Note,
            id,
        );
        let previous = b
            .state_get("buildwatch")
            .await
            .unwrap()
            .map_or(0, |e| e.revision);
        put(&b, &build(id, MAIN, BuildStatus::Fail, false)).await;
        let cursor = json!({"seen":[FIRST,id], "pending":[id]});
        let revision = b
            .state_update("buildwatch", &cursor.to_string(), previous)
            .await
            .unwrap();
        if already_sent {
            // Crash between JetStream's publish acknowledgement and the cursor update.
            b.send_with_id(&note, &format!("buildwatch/{revision}"))
                .await
                .unwrap();
        }
        let gh = github("octo", "2026-11-29T09:00:00Z", HEAD);
        run(if already_sent { &unavailable } else { &gh }, &s, &b, None)
            .await
            .unwrap();
        run(&unavailable, &s, &b, None).await.unwrap();
        let count = notes(&b)
            .await
            .iter()
            .filter(|n| n.note.body.contains(id))
            .count();
        assert_eq!(count, 1);
    }
}

#[tokio::test]
async fn a_failed_github_read_does_not_drop_or_block_independent_runs() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let gh = github("octo", "2026-11-29T09:00:00Z", HEAD);
    let unavailable = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":MAIN}}).to_string(),
        )
        .fail("pulls?", "secret upstream error");
    put(&b, &build(FIRST, HEAD, BuildStatus::Fail, false)).await;
    put(&b, &build(SECOND, MAIN, BuildStatus::Fail, false)).await;
    let err = run(&unavailable, &s, &b, Some("20261129-080000-000000"))
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("secret"));
    assert!(notes(&b).await[0].note.body.contains(SECOND));
    run(&gh, &s, &b, None).await.unwrap();
    let sent = notes(&b).await;
    assert_eq!(sent.len(), 2);
    assert!(sent[1].note.body.contains(FIRST));
}

#[tokio::test]
async fn recovery_delivers_healthy_runs_and_retries_each_failed_read() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let third = "20261129-091000-000003";
    let new = "20261129-091001-000004";
    let cursor = json!({"seen":[FIRST,SECOND,third], "pending":[FIRST,SECOND,third]});
    b.state_update("buildwatch", &cursor.to_string(), 0)
        .await
        .unwrap();
    b.build_put(&format!("run.{FIRST}"), b"private malformed summary")
        .await
        .unwrap();
    put(&b, &build(SECOND, HEAD, BuildStatus::Fail, false)).await;
    for id in [third, new] {
        put(&b, &build(id, MAIN, BuildStatus::Fail, false)).await;
    }
    let unavailable = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":MAIN}}).to_string(),
        )
        .fail("pulls?", "private GitHub error");
    let err = run(&unavailable, &s, &b, None).await.unwrap_err();
    assert!(!err.to_string().contains("private"));
    let sent = notes(&b).await;
    assert_eq!(sent.len(), 1);
    for id in [third, new] {
        assert!(sent[0].note.body.contains(id));
    }
    for id in [FIRST, SECOND] {
        assert!(!sent[0].note.body.contains(id));
    }
    let staged: serde_json::Value =
        serde_json::from_str(&b.state_get("buildwatch").await.unwrap().unwrap().value).unwrap();
    assert_eq!(staged, json!({"seen":[third,new], "pending":[]}));

    put(&b, &build(FIRST, MAIN, BuildStatus::Fail, false)).await;
    let gh = github("octo", "2026-11-29T09:00:00Z", HEAD);
    let (one, two) = tokio::join!(run(&gh, &s, &b, None), run(&gh, &s, &b, None));
    one.unwrap();
    two.unwrap();
    run(&gh, &s, &b, None).await.unwrap();
    let sent = notes(&b).await;
    assert_eq!(sent.len(), 2);
    for id in [FIRST, SECOND, third, new] {
        assert_eq!(sent.iter().filter(|n| n.note.body.contains(id)).count(), 1);
    }
}

#[tokio::test]
async fn a_rejected_step_request_is_silent_but_blocked_and_builder_not_runs_alert() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let third = "20261129-091000-000003";
    let mut rejected = build(FIRST, MAIN, BuildStatus::NotRun, false);
    rejected.reason = Some("step \"help\" is not in the imported recipe r36190".into());
    rejected.not_run_cause = Some(NotRunCause::InvalidRequest);
    put(&b, &rejected).await;
    let mut blocked = build(SECOND, MAIN, BuildStatus::NotRun, false);
    blocked.reason = None;
    let mut step = StepSummary::new("check", StepStatus::NotRun);
    step.reason = Some("needs tool:cmake: not on PATH".into());
    blocked.steps.push(step);
    put(&b, &blocked).await;
    let mut builder = build(third, MAIN, BuildStatus::NotRun, false);
    builder.reason = Some("dependency fetch: no route to the registry".into());
    put(&b, &builder).await;
    let gh = github("octo", "2026-11-29T09:00:00Z", MAIN);
    run(&gh, &s, &b, Some("20261129-080000-000000"))
        .await
        .unwrap();
    let sent = notes(&b).await;
    assert_eq!(sent.len(), 1);
    for id in [SECOND, third] {
        assert!(sent[0].note.body.contains(id));
    }
    assert!(!sent[0].note.body.contains(FIRST));
    // The rejected request is consumed, not retried on the next tick.
    let staged: serde_json::Value =
        serde_json::from_str(&b.state_get("buildwatch").await.unwrap().unwrap().value).unwrap();
    assert_eq!(staged, json!({"seen":[FIRST,SECOND,third], "pending":[]}));
    run(&gh, &s, &b, None).await.unwrap();
    assert_eq!(notes(&b).await.len(), 1);
}

#[tokio::test]
async fn a_merge_build_loses_eligibility_when_main_moves_during_the_read() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let mut build = build(FIRST, HEAD, BuildStatus::Fail, false);
    build.base = Some("main".into());
    build.base_sha = Some(MAIN.into());
    put(&b, &build).await;
    let gh = github("octo", "2026-11-29T09:00:00Z", HEAD);
    // The build merged onto the first main. The final read sees the next one.
    gh.rules.lock().unwrap()[0].2 = true;
    let gh = gh.on(
        "git/ref/heads/main",
        &json!({"object":{"sha":"3".repeat(40)}}).to_string(),
    );
    run(&gh, &s, &b, Some("20261129-080000-000000"))
        .await
        .unwrap();
    assert!(notes(&b).await.is_empty());
}
