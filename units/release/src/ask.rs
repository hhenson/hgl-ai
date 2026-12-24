//! Asking the forge adaptor what the forge has now (`req.forge.read`): the open issues with
//! a label, and the statuses of a commit. An answer is whole or refused, and a refusal is
//! never read as "none" (hgl-ai#4352).

use anyhow::{Context as _, Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{Answer, Draft, Hub, HubError, Reply, clock::whole_second_up, way::State as Said};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::schema;

/// The adaptor answered that it cannot say, such as for a label that the repository does
/// not have. A person has to put that right, so the run waits and does not stop.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

#[derive(Clone, Debug, Deserialize)]
pub struct OpenIssue {
    pub issue: u64,
    pub title: String,
}

/// The newest status of a context on a commit.
#[derive(Clone, Debug, Deserialize)]
pub struct Status {
    pub context: String,
    pub state: String,
    pub by: String,
    pub url: Option<String>,
}

pub async fn open_issues(
    hub: &dyn Hub,
    repo: &str,
    label: &str,
    wait: Duration,
) -> Result<Vec<OpenIssue>> {
    let body = json!({ "op": "open_issues", "repo": repo, "label": label });
    let mut value = read(hub, body, wait).await?;
    ensure!(
        value["repo"] == repo && value["label"] == label,
        "the forge adaptor answered another question"
    );
    Ok(serde_json::from_value(value["issues"].take())?)
}

pub async fn statuses(
    hub: &dyn Hub,
    repo: &str,
    commit: &str,
    wait: Duration,
) -> Result<Vec<Status>> {
    let body = json!({ "op": "commit_statuses", "repo": repo, "commit": commit });
    let mut value = read(hub, body, wait).await?;
    ensure!(
        value["repo"] == repo && value["commit"] == commit,
        "the forge adaptor answered another question"
    );
    Ok(serde_json::from_value(value["statuses"].take())?)
}

async fn read(hub: &dyn Hub, body: Value, wait: Duration) -> Result<Value> {
    let value = ask(hub, "forge", Draft::new("req.forge.read", body), wait).await?;
    ensure!(
        schema::accepts("forge-read-result.v1", &value),
        "the forge adaptor's answer does not match its contract"
    );
    Ok(value)
}

/// Send the request to `unit` and give the value of its reply. An error is [`Refused`] or
/// the hub's where it is one, and else no answer.
pub async fn ask(hub: &dyn Hub, unit: &str, request: Draft, wait: Duration) -> Result<Value> {
    let until = whole_second_up(hub.clock().now() + wait);
    let answer = hub.request(request, until).await.map_err(|e| match e {
        e @ HubError::Unreachable { .. } => anyhow::Error::from(e),
        // The run can say this one.
        e => anyhow::anyhow!("the unit {unit} cannot be asked: {e}"),
    })?;
    let Answer::Reply(m) = answer else {
        anyhow::bail!("the unit {unit} did not answer");
    };
    let of_unit = m.env.sender.strip_prefix(unit);
    ensure!(
        of_unit.is_some_and(|rest| rest.is_empty() || rest.starts_with('.')),
        "another unit answered for {unit}"
    );
    let reply = Reply::of(&m.body).with_context(|| format!("the reply of {unit} is no reply"));
    let (_, reply) = reply?;
    if reply.state == Said::Refused {
        return Err(Refused(reply.reason.unwrap_or_default()).into());
    }
    Ok(reply.value.unwrap_or_default())
}
