//! Asking the forge adaptor for an issue (`req.forge.write`, `create_issue`).

use anyhow::{Context as _, Result};
use chrono::{Duration, SecondsFormat};
use hgl_ai_kit::{Draft, Hub, Time};
use serde_json::json;

use crate::ask::{Refused, ask};

/// One issue. The adaptor files it once for its key, and refuses the key with another body:
/// all of it has to be the same when it is asked again.
pub struct Issue<'a> {
    pub key: String,
    pub repo: &'a str,
    pub title: String,
    pub body: String,
    /// At or before the first time that it is asked.
    pub first: Time,
}

/// File it, or find the one that an earlier try filed. Its number.
pub async fn file(hub: &dyn Hub, issue: &Issue<'_>, wait: Duration) -> Result<u64> {
    let request = Draft::new(
        "req.forge.write",
        json!({
            "op": "create_issue", "key": issue.key, "repo": issue.repo,
            "title": issue.title, "body": issue.body,
            "first_attempt": issue.first.to_rfc3339_opts(SecondsFormat::Secs, true),
        }),
    );
    let asked = ask(hub, "forge", request.v(2), wait).await;
    let value = asked.map_err(|e| match e.downcast::<Refused>() {
        Ok(Refused(why)) => anyhow::anyhow!("the forge adaptor refused the issue: {why}"),
        Err(e) => e,
    })?;
    let number = value["number"].as_u64().filter(|n| *n > 0);
    number
        .filter(|_| value["op"] == "create_issue" && value["key"] == issue.key.as_str())
        .context("the forge adaptor's reply does not name the issue")
}
