//! Asking the forge adaptor what the forge has now (`req.forge.read`): the open issues with
//! a label, and the statuses of a commit. An answer is whole or refused, and a refusal is
//! never read as "none" (hgl-ai#4352).

use anyhow::{Context as _, Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, HubError, Reply, clock::whole_second_up, hub::is_host, way::State as Said,
};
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
        schema::accepts("forge-read-result.v1", &value) && one_list(&value),
        "the forge adaptor's answer does not match its contract"
    );
    Ok(value)
}

fn one_list(value: &Value) -> bool {
    let present = ["label", "issues", "commit", "statuses"].map(|key| value.get(key).is_some());
    matches!(
        present,
        [true, true, false, false] | [false, false, true, true]
    )
}

/// Whether `sender` is the unit: a builder or a tester is one on its host, any other has
/// the one name.
pub fn is_unit(sender: &str, unit: &str) -> bool {
    let host = sender.strip_prefix(unit).and_then(|s| s.strip_prefix('.'));
    match unit {
        "builder" | "tester" => sender == unit || host.is_some_and(is_host),
        _ => sender == unit,
    }
}

/// Send the request to `unit` and give the value of its reply. An error is [`Refused`] or
/// the hub's where it is one, and else no answer.
pub async fn ask(hub: &dyn Hub, unit: &str, request: Draft, wait: Duration) -> Result<Value> {
    let reply = reply(hub, unit, request, wait).await?;
    if reply.state == Said::Refused {
        return Err(Refused(reply.reason.unwrap_or_default()).into());
    }
    Ok(reply.value.unwrap_or_default())
}

/// Send the request to `unit` and give its reply, also one that refuses. An error is the
/// hub's where it is one, and else no answer.
pub async fn reply(hub: &dyn Hub, unit: &str, request: Draft, wait: Duration) -> Result<Reply> {
    let until = whole_second_up(hub.clock().now() + wait);
    let answer = hub.request(request, until).await.map_err(|e| match e {
        e @ HubError::Unreachable { .. } => anyhow::Error::from(e),
        // The run can say this one.
        e => anyhow::anyhow!("the unit {unit} cannot be asked: {e}"),
    })?;
    let Answer::Reply(m) = answer else {
        anyhow::bail!("the unit {unit} did not answer");
    };
    ensure!(
        is_unit(&m.env.sender, unit),
        "another unit answered for {unit}"
    );
    let reply = Reply::of(&m.body).with_context(|| format!("the reply of {unit} is no reply"));
    Ok(reply?.1)
}

#[cfg(test)]
mod tests {
    use super::is_unit;

    #[test]
    fn only_a_builder_and_a_tester_have_a_host_in_their_name() {
        for (sender, unit) in [
            ("forge", "forge"),
            ("builder", "builder"),
            ("builder.build-a", "builder"),
            ("tester.test-a", "tester"),
        ] {
            assert!(is_unit(sender, unit), "{sender}");
        }
        for (sender, unit) in [
            ("forge.build-a", "forge"),
            ("forgery", "forge"),
            ("builder.", "builder"),
            ("builder.a.b", "builder"),
            ("builder.Not a host", "builder"),
            ("tester.build-a", "builder"),
        ] {
            assert!(!is_unit(sender, unit), "{sender}");
        }
    }
}

#[test]
fn neither_list_can_carry_even_one_field_of_the_other() {
    for (own, other) in [
        (["label", "issues"], ["commit", "statuses"]),
        (["commit", "statuses"], ["label", "issues"]),
    ] {
        let mut value = json!({"repo":"demo","as_of":"20261224T060000Z"});
        let fields = json!({"commit":"a".repeat(40),"statuses":[],"label":"bug","issues":[]});
        for key in own {
            value[key] = fields[key].clone();
        }
        assert!(one_list(&value));
        for key in other {
            let mut mixed = value.clone();
            mixed[key] = fields[key].clone();
            assert!(!one_list(&mixed));
        }
    }
}
