//! `req.forge.read`: the statuses of a commit, or the open issues with a label, as the
//! forge has them now (hgl-ai#4345). A release is decided by the answer, so it is whole or
//! refused: what could not be read never looks like an empty list.
use super::{Ingress, later, pulls::checks, sync::date};
use crate::{Error, ForgejoForge, MAX_JSON, schema};
use hgl_ai_kit::{
    Hub, Message, Reply, Time, clock::utc_stamp, hub::nats::MAX_MESSAGE_BYTES, redact::redact,
};
use serde_json::{Value, json};

pub(super) const REQUEST: &str = "req.forge.read";
/// The most bytes of an answer's value: the envelope around it needs some of a message.
const MAX_ANSWER: usize = MAX_MESSAGE_BYTES - (16 << 10);
const UNUSABLE: &str = "the forge gave no usable answer";

enum Wanted {
    Statuses(String),
    Issues(String),
}

/// A request that is still to be read on the forge.
pub(super) struct Waiting {
    repo: String,
    wanted: Wanted,
    until: Option<Time>,
}

/// As for a refresh: where `Later` sends the answer, nobody gets this one.
pub(super) async fn answer(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Reply {
    if ingress.later.join(msg) {
        return Reply::accepted();
    }
    let waiting = match take(ingress, msg) {
        Ok(waiting) => waiting,
        Err(why) => return Reply::refused(why),
    };
    match ingress.later.hold(msg, later::Waiting::Read(waiting)) {
        None => Reply::accepted(),
        Some(waiting) => waiting.reply(ingress, hub).await,
    }
}

fn take(ingress: &Ingress, msg: &Message) -> Result<Waiting, String> {
    if msg.env.v != 1 || !schema::accepts("req.forge.read.v1", &msg.body) {
        return Err("not a req.forge.read.v1".into());
    }
    let text = |field: &str| msg.body[field].as_str().unwrap_or_default().to_owned();
    let repo = text("repo");
    if !ingress.repos.values().any(|r| r.repo == repo) {
        return Err(format!("{repo} is not a repository of the forge adaptor"));
    }
    let (wanted, foreign) = match msg.body["op"].as_str() {
        Some("commit_statuses") => (Wanted::Statuses(text("commit")), "label"),
        _ => (Wanted::Issues(text("label")), "commit"),
    };
    // The contract's reader check of the other read's field. The schema does not make it.
    if msg.body.get(foreign).is_some() {
        return Err(format!("`{foreign}` is not a field of this op"));
    }
    Ok(Waiting {
        repo,
        wanted,
        until: msg.env.until,
    })
}

impl Waiting {
    /// Once the forge has answered, or at the request's `until`.
    pub async fn reply(self, ingress: &Ingress, hub: &dyn Hub) -> Reply {
        let Some(repo) = ingress.repos.values().find(|r| r.repo == self.repo) else {
            return Reply::refused("not a repository of the forge adaptor");
        };
        let clock = hub.clock();
        let late = async {
            match self.until {
                Some(until) => clock.until(until).await,
                None => std::future::pending().await,
            }
        };
        let as_of = utc_stamp(clock.now());
        let read = tokio::select! {
            biased;
            read = self.wanted.read(repo) => read,
            () = late => Err("the forge did not answer in time".into()),
        };
        let mut value = match read {
            Ok(value) => value,
            Err(why) => return Reply::refused(redact(&why)),
        };
        value["repo"] = json!(self.repo);
        value["as_of"] = json!(as_of);
        if !schema::accepts("forge-read-result.v1", &value) {
            return Reply::refused(UNUSABLE);
        }
        if value.to_string().len() > MAX_ANSWER {
            return Reply::refused("the answer is too large for one message of the hub");
        }
        Reply::value(value)
    }
}

fn unread(error: Error) -> String {
    format!("the forge could not be read: {error}")
}

impl Wanted {
    async fn read(&self, repo: &ForgejoForge) -> Result<Value, String> {
        match self {
            Self::Statuses(commit) => {
                let rows = statuses(repo, commit).await?;
                Ok(json!({ "commit": commit, "statuses": rows }))
            }
            Self::Issues(label) => {
                let rows = issues(repo, label).await?;
                Ok(json!({ "label": label, "issues": rows }))
            }
        }
    }
}

fn stamp(value: &Value) -> Option<String> {
    Some(utc_stamp(date(value)?.to_utc()))
}

async fn statuses(repo: &ForgejoForge, commit: &str) -> Result<Vec<Value>, String> {
    let rows = checks::rows(repo, commit).await.map_err(unread)?;
    if rows.is_empty() {
        // Forgejo gives a commit that it does not have no statuses, and no error.
        let api = repo.repo_api(&repo.repo).map_err(unread)?;
        let path = format!("{api}/git/commits/{commit}?stat=false&verification=false&files=false");
        let found = repo.get_opt("commit", &path, MAX_JSON).await;
        let found = found.map_err(unread)?;
        let found = found.ok_or("the commit is not in the repository")?;
        if found["sha"] != *commit {
            return Err(UNUSABLE.into());
        }
    }
    rows.iter()
        .map(|row| status(row).ok_or_else(|| UNUSABLE.into()))
        .collect()
}

/// None: a row without its context, its state, who set it or when.
fn status(row: &Value) -> Option<Value> {
    let state = row.get("status").or_else(|| row.get("state"))?.as_str()?;
    let state = match state {
        "pending" | "success" | "failure" | "warning" => state,
        _ => "error",
    };
    let mut status = json!({
        "context": row["context"].as_str()?,
        "state": state,
        "by": row["creator"]["login"].as_str()?,
        "at": stamp(&row["created_at"])?,
    });
    for (field, of) in [("text", "description"), ("url", "target_url")] {
        if let Some(text) = row[of].as_str().filter(|text| !text.is_empty()) {
            status[field] = json!(text);
        }
    }
    Some(status)
}

async fn issues(repo: &ForgejoForge, label: &str) -> Result<Vec<Value>, String> {
    let api = repo.repo_api(&repo.repo).map_err(unread)?;
    // All of them, and each row's own labels count. The forge's `labels` filter can hide
    // an issue: of two labels with one name it wants both, and it splits a name at a comma.
    let path = format!("{api}/issues?state=open&type=issues");
    let rows = match repo.list("open issues", &path).await {
        // One was opened or closed meanwhile.
        Err(Error::ListingChanged(_)) => repo.list("open issues", &path).await,
        read => read,
    };
    let mut found = Vec::new();
    for row in rows.map_err(unread)? {
        if let Some(issue) = issue(&row, label).ok_or(UNUSABLE)? {
            found.push(issue);
        }
    }
    if found.is_empty() {
        // Read after the issues, so a label that was renamed meanwhile is not there.
        let path = format!("{api}/labels");
        let labels = repo.list("labels", &path).await.map_err(unread)?;
        if !labels.iter().any(|row| row["name"] == label) {
            return Err("the repository has no label of this name".into());
        }
    }
    found.sort_by_key(|issue| issue["issue"].as_u64());
    Ok(found)
}

/// None: the row cannot be read. Some(None): it is a pull request, or has not the label.
fn issue(row: &Value, label: &str) -> Option<Option<Value>> {
    if row["pull_request"].is_object() {
        return Some(None);
    }
    let labels = row["labels"].as_array()?.iter();
    let labels: Vec<&str> = labels.map(|l| l["name"].as_str()).collect::<Option<_>>()?;
    if row["state"] != "open" {
        return None;
    }
    if !labels.contains(&label) {
        return Some(None);
    }
    Some(Some(json!({
        "issue": row["number"].as_u64()?,
        "title": row["title"].as_str()?,
        "labels": labels,
        "updated_at": stamp(&row["updated_at"])?,
    })))
}
