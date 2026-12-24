//! Asking the forge adaptor for an issue (`req.forge.write`, `create_issue`).

use anyhow::{Context as _, Result, ensure};
use chrono::{Duration, SecondsFormat};
use hgl_ai_kit::{
    Answer, Draft, Hub, HubError, Reply, Time, clock::whole_second_up, way::State as Said,
};
use serde_json::json;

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
    let until = whole_second_up(hub.clock().now() + wait);
    let answer = hub.request(request.v(2), until).await;
    let answer = answer.map_err(|e| match e {
        e @ HubError::Unreachable { .. } => anyhow::Error::from(e),
        // The run can say this one.
        e => anyhow::anyhow!("the forge adaptor cannot be asked: {e}"),
    })?;
    let Answer::Reply(m) = answer else {
        anyhow::bail!("the forge adaptor did not answer whether the issue is filed");
    };
    ensure!(
        m.env.sender == "forge",
        "another unit answered for the forge"
    );
    let (_, reply) = Reply::of(&m.body).context("the forge adaptor's reply is no reply")?;
    if reply.state == Said::Refused {
        let why = reply.reason.unwrap_or_default();
        anyhow::bail!("the forge adaptor refused the issue: {why}");
    }
    let value = reply.value.unwrap_or_default();
    let number = value["number"].as_u64().filter(|n| *n > 0);
    number
        .filter(|_| value["op"] == "create_issue" && value["key"] == issue.key.as_str())
        .context("the forge adaptor's reply does not name the issue")
}
