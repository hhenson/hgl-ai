//! Join a bridge-stamped Ready to a same-repository PR. The task owns
//! the branch. The forge assigns the PR number. A SHA proves neither.
use super::{Delivery, ForgejoForge, Ingress, Settings, record};
use crate::{
    fact::{Binding, digest, exact_commit},
    invalid,
};
use hgl_ai_kit::{
    Handled, Hub, Message,
    hub::{is_host, is_id, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

mod provider;

pub(super) const SUBJECT: &str = "evt.roles.ready";

// Explicit, opt-in ownership on a shared forge. No inferred association
// from issue text, a branch name convention, or the PR's current commit.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    repo: String,
    issue: u64,
    bridge: String,
    branch: String,
    label: String,
    paths: Vec<String>,
    writer_id: u64,
}

fn branch_ok(branch: &str) -> bool {
    !branch.starts_with('-')
        && !branch.starts_with("refs/")
        && !branch.contains("..")
        && !branch.ends_with('.')
        && branch.len() <= 255
        && branch.split('/').all(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && !s.ends_with(".lock")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

fn clean_path(path: &str) -> bool {
    !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub(super) fn validate(cfg: &Settings) -> crate::Result<()> {
    let mut tasks = BTreeSet::new();
    let mut branches = BTreeSet::new();
    for row in &cfg.ready {
        if !cfg.repositories.contains(&row.repo)
            || row.issue == 0
            || row.writer_id == 0
            || !tasks.insert((&row.repo, row.issue))
            || !branches.insert((&row.repo, &row.branch))
            || !row.bridge.strip_prefix("bridge.").is_some_and(is_host)
            || !branch_ok(&row.branch)
            || !branch_ok(&cfg.main_branch)
            || row.branch == cfg.main_branch
            || row.label.trim().is_empty()
            || row.paths.is_empty()
            || row
                .paths
                .iter()
                .any(|p| !clean_path(p.strip_suffix('/').unwrap_or(p)))
        {
            return Err(invalid("invalid or ambiguous forge Ready assignment"));
        }
    }
    Ok(())
}

impl Assignment {
    fn owns(&self, path: &str) -> bool {
        clean_path(path)
            && self.paths.iter().any(|p| {
                if p.ends_with('/') {
                    path.starts_with(p)
                } else {
                    path == p
                }
            })
    }
}

#[derive(Serialize, Deserialize)]
struct Intent {
    repository: String,
    issue: u64,
    branch: String,
    base: String,
    writer_id: u64,
    marker: String,
    pr: Option<u64>,
}

impl Intent {
    fn body(&self) -> String {
        format!(
            "Refs #{}\n\n<!-- forge-task-{} -->",
            self.issue, self.marker
        )
    }
}

struct Ready<'a> {
    assignment: &'a Assignment,
    repo: &'a ForgejoForge,
    head: &'a str,
    base: &'a str,
}

// Refused inputs are permanent. Transport, publication and ambiguous
// mutation outcomes stay with the kit for retry or the operator's skip.
type Result<T> = std::result::Result<T, Handled>;
fn retry() -> Handled {
    Handled::Stuck("could not confirm Ready on the forge".into())
}
fn refuse() -> Handled {
    Handled::Refused("invalid or conflicting Ready".into())
}

fn check(msg: &Message) -> Result<()> {
    if msg.env.kind != SUBJECT
        || msg.env.v != 1
        || !msg.env.sender.strip_prefix("bridge.").is_some_and(is_host)
        || msg.env.role.as_deref() != Some("implementor")
        || !msg.body["text"].as_str().is_some_and(|s| !s.is_empty())
        || msg
            .body
            .get("branch")
            .is_some_and(|b| !b.as_str().is_some_and(branch_ok))
        || msg
            .body
            .get("override")
            .is_some_and(|v| !v.as_str().is_some_and(is_id))
    {
        return Err(refuse());
    }
    // Compatibility with v1 examples. Authorship never grants ownership.
    if let Some(row) = msg.body.get("ready_authors") {
        let about = msg.env.about.as_ref().ok_or_else(refuse)?;
        if row["task"]["repo"].as_str() != about.repo.as_deref()
            || row["task"]["issue"].as_u64() != about.issue
            || !row["families"].as_array().is_some_and(|a| {
                a.iter().all(|v| {
                    v.as_str().is_some_and(|s| {
                        s.len() <= 23
                            && s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                            && s.bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    })
                })
            })
        {
            return Err(refuse());
        }
    }
    Ok(())
}

pub(super) async fn handle(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    apply(ingress, hub, msg)
        .await
        .map_or_else(|result| result, |()| Handled::Done)
}

async fn apply(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<()> {
    check(msg)?;
    let about = msg.env.about.as_ref().ok_or_else(refuse)?;
    let name = about.repo.as_ref().ok_or_else(refuse)?;
    let issue = about.issue.filter(|&i| i > 0).ok_or_else(refuse)?;
    let head = about
        .head
        .as_deref()
        .filter(|s| exact_commit(s))
        .ok_or_else(refuse)?;
    let Some(row) = ingress
        .ready
        .iter()
        .find(|r| &r.repo == name && r.issue == issue)
    else {
        // Other stacks share the stream.
        return Ok(());
    };
    let branch = msg.body["branch"].as_str();
    if row.bridge != msg.env.sender
        || branch.is_some_and(|s| s != row.branch)
        || about.pr.is_some_and(|p| p == 0 || p == issue)
    {
        return Err(refuse());
    }
    let repo = ingress
        .repos
        .values()
        .find(|r| &r.repo == name)
        .ok_or_else(refuse)?;
    let ready = Ready {
        assignment: row,
        repo,
        head,
        base: &ingress.main_branch,
    };
    let key = format!("doc.forge.binding.{}", digest(&(name, issue)));
    let full = repo.full(name);
    let saved = hub.doc_get(&key).await.map_err(|_| retry())?;
    let (mut intent, revision) = match saved {
        Some(doc) => {
            let intent: Intent = serde_json::from_value(doc.value).map_err(|_| retry())?;
            if intent.repository != full
                || intent.issue != issue
                || intent.branch != row.branch
                || intent.base != ready.base
                || intent.writer_id != row.writer_id
                || intent.pr.zip(about.pr).is_some_and(|(a, b)| a != b)
            {
                return Err(refuse());
            }
            (intent, Some(doc.revision))
        }
        None => (
            Intent {
                repository: full,
                issue,
                branch: row.branch.clone(),
                base: ready.base.into(),
                writer_id: row.writer_id,
                marker: new_id(),
                pr: None,
            },
            None,
        ),
    };
    // Old branchless messages can refresh an independently proven binding.
    if branch.is_none() && intent.pr.is_none() {
        return Err(refuse());
    }
    let request = format!("ready:{}", msg.env.id);
    if let Some(pr) = intent.pr {
        let pending = record::key(name, pr);
        let _guard = ingress.lock(&pending).await;
        if record::completed(hub, &pending, &request)
            .await
            .map_err(|_| retry())?
        {
            return Ok(());
        }
    }

    let base = ready.live().await?;
    let files = repo
        .compare_files(name, &base, head)
        .await
        .map_err(|_| retry())?;
    if files.is_empty() || !files.iter().all(|p| row.owns(p)) {
        return Err(refuse());
    }

    // The kit serializes Ready handling. Commit the random marker before
    // the first POST. Always reconcile before retrying an uncertain write.
    let existing = ready.branch_pr().await?;
    let revision = match revision {
        Some(r) => r,
        None => {
            if existing.is_some() || about.pr.is_some() {
                return Err(refuse());
            }
            hub.doc_create(&key, json!(intent))
                .await
                .map_err(|_| retry())?
        }
    };
    let number = match existing {
        Some(n) => n,
        None if intent.pr.is_some() || about.pr.is_some() => return Err(refuse()),
        None => {
            let created = ready.open(&intent, &base).await?;
            if ready.branch_pr().await? != Some(created) {
                return Err(retry());
            }
            created
        }
    };
    if number == issue
        || intent.pr.is_some_and(|p| p != number)
        || about.pr.is_some_and(|p| p != number)
    {
        return Err(refuse());
    }

    // A webhook may already have published the unbound PR. Serialize
    // this fresh, supplemental snapshot with webhook and startup reads.
    let pending = record::key(name, number);
    let _guard = ingress.lock(&pending).await;
    record::resume(hub, &pending).await.map_err(|_| retry())?;
    let pull = ready.current(&intent, number, &base).await?;
    if intent.pr.is_none() {
        intent.pr = Some(number);
        hub.doc_update(&key, json!(intent), revision)
            .await
            .map_err(|_| retry())?;
    }
    let payload = json!({"action":"opened","pull_request":pull});
    let mut events = ingress
        .observations(repo, Delivery::PullRequest, &payload, None)
        .await
        .map_err(|_| retry())?;
    events.first_mut().ok_or_else(retry)?.binding = Some(Binding { issue, files });
    record::publish(hub, repo, events, &payload, Some(&request))
        .await
        .map_err(|_| retry())
}
