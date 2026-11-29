use super::*;
use crate::precheck::Rules;

#[tokio::test]
async fn pc7_keeps_signed_request_until_sendback_even_after_ready() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-7","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    s.note_authors = vec!["fleet".into()];
    for (author, sendback, verdict) in [
        ("fleet", false, "findings"),
        ("foreign", false, "pass"),
        ("fleet", true, "pass"),
    ] {
        let mut comments = vec![
            serde_json::json!({"user":{"login":author},"created_at":"2026-01-01T00:00:00Z","body":"[codex] (worker 5) @codex review"}),
        ];
        if sendback {
            comments.push(serde_json::json!({"user":{"login":"fleet"},"created_at":"2026-01-02T00:00:00Z","body":"[codex] Sent back: fix"}));
        }
        comments.push(serde_json::json!({"user":{"login":"fleet"},"created_at":"2026-01-03T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {HEAD}")}));
        let gh = FakeGh::default()
            .on(
                "issues/7/comments",
                &serde_json::Value::Array(comments).to_string(),
            )
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":"0a".repeat(20)}}).to_string(),
            )
            .on("pulls/7", &fixture("pr-open.json"));
        assert_eq!(
            crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
                .await
                .unwrap()
                .verdict,
            verdict
        );
    }
}

#[tokio::test]
async fn unknown_enabled_mechanical_rule_is_an_error() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-9","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let err = crate::precheck::evaluate(&FakeGh::default(), &s, &b, "alpha", 7, HEAD)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("PC-9"));
}

#[tokio::test]
async fn unknown_mergeability_is_retryable_error() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-2","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let mut pull: serde_json::Value = serde_json::from_str(&fixture("pr-open.json")).unwrap();
    pull["mergeable"] = serde_json::Value::Null;
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}",
        )
        .on("pulls/7", &pull.to_string());
    let err = crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("retry"));
}

#[tokio::test]
async fn pc5_accepts_a_standing_short_ready_when_pc1_is_absent() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-5","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    s.note_authors = vec!["fleet".into()];
    let comments = serde_json::json!([{"user":{"login":"fleet"},"created_at":"2026-01-01T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {}\nmodel: gpt-6.1-terra; docs-only validation", &HEAD[..8])}]).to_string();
    let gh = FakeGh::default()
        .on("issues/7/comments", &comments)
        .on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}",
        )
        .on("pulls/7", &fixture("pr-open.json"));
    assert_eq!(
        crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
            .await
            .unwrap()
            .verdict,
        "pass"
    );
}

#[tokio::test]
async fn pc3_alone_reads_short_ready_and_configured_clone_url() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-3","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str], success: bool| -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("missing-config"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success);
        String::from_utf8(out.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "-b", "main"], true);
    std::fs::write(dir.path().join("conflict.txt"), "base\n").unwrap();
    git(&["add", "."], true);
    git(&["commit", "-qm", "base"], true);
    git(&["checkout", "-qb", "feature"], true);
    std::fs::write(dir.path().join("conflict.txt"), "feature\n").unwrap();
    git(&["commit", "-qam", "feature"], true);
    git(&["checkout", "-q", "main"], true);
    std::fs::write(dir.path().join("conflict.txt"), "main\n").unwrap();
    git(&["commit", "-qam", "main"], true);
    let main = git(&["rev-parse", "HEAD"], true);
    git(&["checkout", "-q", "feature"], true);
    git(&["merge", "--no-ff", "main"], false);
    std::fs::write(dir.path().join("conflict.txt"), "resolved\n").unwrap();
    git(&["add", "."], true);
    git(&["commit", "-qm", "resolve"], true);
    let head = git(&["rev-parse", "HEAD"], true);
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    s.note_authors = vec!["fleet".into()];
    s.clone_url = dir.path().to_string_lossy().into_owned();
    let mut pull: serde_json::Value = serde_json::from_str(&fixture("pr-open.json")).unwrap();
    pull["head"]["sha"] = head.as_str().into();
    let comments = serde_json::json!([{"user":{"login":"fleet"},"created_at":"2026-01-01T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {}\nconflict.txt resolved", &head[..8])}]).to_string();
    let gh = FakeGh::default()
        .on("issues/7/comments", &comments)
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":main}}).to_string(),
        )
        .on("pulls/7", &pull.to_string());
    assert_eq!(
        crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, &head)
            .await
            .unwrap()
            .verdict,
        "pass"
    );
}

#[tokio::test]
async fn pc6_counts_only_allowed_replies_to_earlier_head() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-6","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    s.note_authors = vec!["fleet".into()];
    s.review_bot = "reviewer-bot".into();
    let old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    for (commit, reply, verdict) in [
        (old, "foreign", "findings"),
        (old, "fleet", "pass"),
        (HEAD, "foreign", "pass"),
    ] {
        let page = serde_json::json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"isResolved":true,"comments":{"totalCount":2,"nodes":[{"author":{"login":"reviewer-bot"},"originalCommit":{"oid":commit}},{"author":{"login":reply}}]}}]}}}}}).to_string();
        let gh = FakeGh::default()
            .on("graphql", &page)
            .on(
                "git/ref/heads/main",
                "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}",
            )
            .on("pulls/7", &fixture("pr-open.json"));
        assert_eq!(
            crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
                .await
                .unwrap()
                .verdict,
            verdict
        );
    }
}

#[tokio::test]
async fn rules_are_read_at_the_hub_revision_and_scoped() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    assert!(Rules::read(&b).await.is_err());
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-1","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"],"repos":["alpha"]},
        {"id":"PC-2","status":"retired","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]},
        {"id":"PC-3","status":"trial","kind":"judgement","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    let rev = b.precheck_rules_set(&value, 0).await.unwrap();
    let rules = Rules::read(&b).await.unwrap();
    assert_eq!(rules.revision, rev);
    assert!(rules.enabled("PC-1", "alpha", "owner/alpha"));
    assert!(!rules.enabled("PC-1", "beta", "owner/beta"));
    assert!(!rules.enabled("PC-2", "alpha", "owner/alpha"));
    assert!(!rules.enabled("PC-3", "alpha", "owner/alpha"));
    assert!(!rules.enabled("PC-4", "alpha", "owner/alpha"));
}

#[tokio::test]
async fn intervening_push_is_refused_and_foreign_ready_is_ignored() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-1","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    s.note_authors = vec!["fleet".into()];
    let pull = fixture("pr-open.json");
    let mut changed: serde_json::Value = serde_json::from_str(&pull).unwrap();
    changed["head"]["sha"] = "2f461fa77bba922fe81383df4c475feb58b7c233".into();
    let comments = serde_json::json!([{"user":{"login":"foreign"},"created_at":"2026-01-01T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {HEAD}")}]).to_string();
    let main = "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}";
    let gh = FakeGh::default()
        .on("issues/7/comments", &comments)
        .on("git/ref/heads/main", main)
        .on("pulls/7", &pull);
    let result = crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
        .await
        .unwrap();
    assert_eq!(result.verdict, "findings");
    assert_eq!(result.findings[0].rule, "PC-1");
    let gh = FakeGh::default()
        .on("issues/7/comments", &comments)
        .on("git/ref/heads/main", main)
        .once("pulls/7", &pull)
        .on("pulls/7", &changed.to_string());
    assert!(
        crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sensitive_pr_text_is_reported_without_echoing_it() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-4","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&value, 0).await.unwrap();
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let secret = format!("ghp_{}", "a".repeat(36));
    let main = "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}";
    for field in ["title", "body", "branch"] {
        let mut pull: serde_json::Value = serde_json::from_str(&fixture("pr-open.json")).unwrap();
        if field == "branch" {
            pull["head"]["ref"] = secret.as_str().into();
        } else {
            pull[field] = secret.as_str().into();
        }
        let gh = FakeGh::default()
            .on("Accept: application/vnd.github.v3.diff", "")
            .on("issues/7/comments", "[]")
            .on("git/ref/heads/main", main)
            .on("pulls/7", &pull.to_string());
        let result = crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
            .await
            .unwrap();
        assert_eq!(result.findings[0].rule, "PC-4");
        assert!(!serde_json::to_string(&result).unwrap().contains(&secret));
    }
    let gh = FakeGh::default()
        .fail("Accept: application/vnd.github.v3.diff", &secret)
        .on("issues/7/comments", "[]")
        .on("git/ref/heads/main", main)
        .on("pulls/7", &fixture("pr-open.json"));
    let error = crate::precheck::evaluate(&gh, &s, &b, "alpha", 7, HEAD)
        .await
        .unwrap_err();
    assert!(!error.to_string().contains(&secret));
}
