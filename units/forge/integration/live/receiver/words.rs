//! What a real Forgejo makes of a comment with the owner's words (#3968).
use super::*;

/// The adaptor's own text, as its unit test has it. It names @writer, and #3 behind a
/// closing word, inside and outside a code block of the owner's.
const QUOTED: &str = include_str!("../../../tests/fixtures/decision.md");

#[tokio::test]
async fn quoted_words_notify_nobody_and_refer_to_nothing() {
    let forge = Forge::start().await;
    // Its pull request is #1.
    let _repo = Repo::new(&forge, "words", false).await;
    let repo = "repos/owner/words";
    for (title, number) in [("the decision's", 2), ("another", 3)] {
        let path = format!("{repo}/issues");
        let made = forge.api("owner", "POST", &path, json!({"title": title}));
        assert_eq!(made.await["number"], number);
    }
    // Only a mention is to reach the writer.
    let watch = format!("{repo}/subscription");
    forge.api("writer", "DELETE", &watch, Value::Null).await;
    // The forge sends and refers from its queues.
    let settle = || {
        let flush = ["manager", "flush-queues"];
        ok(&mut Forge::command(forge.dir.path(), &flush))
    };
    settle();
    forge.api("writer", "PUT", "notifications", json!({})).await;
    let mut seen = Vec::new();
    // The bare words show that both would be seen.
    for text in [QUOTED, "Yes, @writer. Fixes #3"] {
        let path = format!("{repo}/issues/2/comments");
        forge
            .api("owner", "POST", &path, json!({"body": text}))
            .await;
        settle();
        let told = forge
            .api("writer", "GET", "notifications", Value::Null)
            .await;
        let path = format!("{repo}/issues/3/timeline");
        let rows = forge.api("owner", "GET", &path, Value::Null).await;
        let rows = rows.as_array().map_or(0, Vec::len);
        seen.push((told.as_array().unwrap().len(), rows));
    }
    assert_eq!(seen, [(0, 0), (1, 1)]);
    let path = format!("{repo}/issues/3");
    let issue = forge.api("owner", "GET", &path, Value::Null);
    assert_eq!(issue.await["state"], "open");
}
