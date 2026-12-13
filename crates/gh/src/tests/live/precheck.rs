use super::*;
use crate::forge::{Forge, http::Method};
use crate::precheck::Rules;
use crate::testutil::forgejo::{Fixture, Hook};

fn scenario(s: crate::Settings) -> Fixture {
    let fx = forgejo::gate(&s, "alpha");
    fx.api.state().issue(7).comments.clear();
    fx
}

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
            serde_json::json!({"id":1,"user":{"login":author},"created_at":"2026-01-01T00:00:00Z","body":"[codex] (worker 5) @codex review"}),
        ];
        if sendback {
            comments.push(serde_json::json!({"id":2,"user":{"login":"fleet"},"created_at":"2026-01-02T00:00:00Z","body":"[codex] Sent back: fix"}));
        }
        comments.push(serde_json::json!({"id":3,"user":{"login":"fleet"},"created_at":"2026-01-03T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {HEAD}")}));
        let fx = scenario(s.clone());
        fx.api.state().issue(7).comments = comments;
        assert_eq!(
            fx.run(crate::precheck::evaluate(
                &fx.gh, &fx.s, &b, "alpha", 7, HEAD
            ))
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
    let fx = scenario(s);
    let err = fx
        .run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, HEAD,
        ))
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
    let fx = scenario(s);
    fx.api
        .edit_reply("pulls/7", 1, |p| p["mergeable"] = serde_json::Value::Null);
    let err = fx
        .run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, HEAD,
        ))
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
    let comments = serde_json::json!([{"id":1,"user":{"login":"fleet"},"created_at":"2026-01-01T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {}\nmodel: gpt-6.1-terra; docs-only validation", &HEAD[..8])}]).to_string();
    let fx = scenario(s);
    fx.api.state().issue(7).comments = serde_json::from_str(&comments).unwrap();
    assert_eq!(
        fx.run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, HEAD
        ))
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
    let comments = serde_json::json!([{"id":1,"user":{"login":"fleet"},"created_at":"2026-01-01T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {}\nconflict.txt resolved", &head[..8])}]).to_string();
    let fx = scenario(s);
    fx.api.set(|r| {
        r.main = main;
        r.pulls.get_mut(&7).unwrap().head = head.clone();
        r.issue(7).comments = serde_json::from_str(&comments).unwrap();
    });
    assert_eq!(
        fx.run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, &head
        ))
        .await
        .unwrap()
        .verdict,
        "pass"
    );
}

#[tokio::test]
async fn legacy_pc6_does_not_enforce_bot_threads() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let rules = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-6","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    b.precheck_rules_set(&rules, 0).await.unwrap();
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let fx = scenario(s);
    let assessment = fx
        .run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, HEAD,
        ))
        .await
        .unwrap();
    assert_eq!(assessment.verdict, "pass");
    assert!(
        fx.api
            .calls()
            .iter()
            .all(|call| !call.path.contains("/reviews"))
    );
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
    let comments = serde_json::json!([{"id":1,"user":{"login":"foreign"},"created_at":"2026-01-01T00:00:00Z","body":format!("[codex] Ready: alpha#7 at {HEAD}")}]).to_string();
    let fx = scenario(s.clone());
    fx.api.state().issue(7).comments = serde_json::from_str(&comments).unwrap();
    let result = fx
        .run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, HEAD,
        ))
        .await
        .unwrap();
    assert_eq!(result.verdict, "findings");
    assert_eq!(result.findings[0].rule, "PC-1");
    let fx = scenario(s);
    fx.api.state().issue(7).comments = serde_json::from_str(&comments).unwrap();
    fx.api.change_on_read("pulls/7", 2, |r| {
        r.pulls.get_mut(&7).unwrap().head = "2f461fa77bba922fe81383df4c475feb58b7c233".into()
    });
    assert!(
        fx.run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, HEAD
        ))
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
    for field in ["title", "body", "branch"] {
        let fx = scenario(s.clone());
        fx.api.set(|r| {
            let p = r.pulls.get_mut(&7).unwrap();
            p.diff.clear();
            match field {
                "title" => p.title.clone_from(&secret),
                "body" => p.body = Some(secret.clone()),
                _ => p.branch = Some(secret.clone()),
            }
        });
        let result = fx
            .run(crate::precheck::evaluate(
                &fx.gh, &fx.s, &b, "alpha", 7, HEAD,
            ))
            .await
            .unwrap();
        assert_eq!(result.findings[0].rule, "PC-4");
        assert!(!serde_json::to_string(&result).unwrap().contains(&secret));
    }
    let fx = scenario(s);
    // HTTP error bodies are discarded by Forgejo. Inject the same transport
    // error twice to check the diagnostic on both sides of the PC-4 boundary.
    for read in 1..=2 {
        let marker = secret.clone();
        fx.api.on(
            Method::Get,
            "pulls/7.diff",
            read,
            Hook::After(Box::new(move |_| Err(Error::Invalid(marker)))),
        );
    }
    let raw = fx
        .run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
            forge.pr_diff("alpha", 7).await.unwrap_err()
        })
        .await;
    assert!(raw.to_string().contains(&secret));
    let error = fx
        .run(crate::precheck::evaluate(
            &fx.gh, &fx.s, &b, "alpha", 7, HEAD,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(message) if message == "could not read pull request diff")
    );
    assert!(!error.to_string().contains(&secret));
}
