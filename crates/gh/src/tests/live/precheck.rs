use super::*;
use crate::precheck::Rules;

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
