//! Join a bridge-stamped Ready to a same-repository PR. The task owns
//! the branch. The forge assigns the PR number. A SHA proves neither.
use super::{Delivery, ForgejoForge, Ingress, Settings, record, sync};
use crate::{
    fact::{Binding, ForgeFact, digest, exact_commit},
    invalid,
};
use hgl_ai_kit::{
    Doc, Handled, Hub, Message, Revision,
    hub::{Seat, is_host, is_id, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

mod provider;
mod queue;
pub(super) use queue::{checks, handle, workers};

pub(super) const SUBJECT: &str = "evt.roles.ready";

// Explicit, opt-in ownership on a shared forge. No inferred association
// from issue text, a branch name convention, or the PR's current commit.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    repo: String,
    issue: u64,
    bridge: String,
    branch: String,
    label: String,
    paths: Vec<String>,
    writer_id: u64,
    #[serde(skip)]
    wake: std::sync::Arc<tokio::sync::Notify>,
    #[serde(skip)]
    serial: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl Assignment {
    pub(super) fn is_for(&self, repo: &str, issue: u64) -> bool {
        self.repo == repo && self.issue == issue
    }

    // Track moves even if a lost create response delayed the binding.
    // The branch alone never authorizes a Ready publication.
    pub(super) fn tracks(&self, repo: &ForgejoForge, pull: &serde_json::Value) -> bool {
        self.repo == repo.repo
            && pull["head"]["ref"] == self.branch
            && pull["head"]["repo"]["full_name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(&repo.full(&self.repo)))
    }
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
    // A missing flag (including an older claim) is uncertain. Only the
    // claimant can restore it, with proof that no PR was created.
    #[serde(default)]
    unsent: bool,
    // Reset and refusal commit together. A failed acknowledgement or
    // FIFO advance can replay a delivery after a different Ready ran.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    refused: BTreeSet<String>,
    // A 201 supplies a constraint, not yet a verified binding.
    #[serde(default)]
    created: Option<u64>,
    pr: Option<u64>,
    // Only a matching 201 corroborates the ref checked before POST.
    // Older claims saved just the preflight tip under create_head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_head: Option<String>,
    // A 201 at the base has no opening pull_push. Its ref action can
    // be queued behind creation and must not consume the next push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty_opening: Option<String>,
    // Exact refs seen before an uncertain POST could be reconciled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tips: Vec<String>,
}

impl Intent {
    // A later delivery cannot reconstruct the proof of non-creation.
    // Retry an interrupted reset only at the original claim revision.
    async fn restore(&mut self, hub: &dyn Hub, key: &str, claim: Revision) -> Result<()> {
        self.unsent = true;
        let reset = json!(self);
        loop {
            match hub.doc_update(key, reset.clone(), claim).await {
                Ok(_) => return Ok(()),
                Err(e) if super::read::transient_lookup(&e) => super::read::backoff(hub).await,
                Err(hgl_ai_kit::HubError::Conflict { .. }) => {
                    // A lost acknowledgement can hide a committed reset.
                    // Verify the entire binding without taking a newer revision.
                    let current = lookup(hub, key).await?.ok_or_else(retry)?;
                    if current.revision > claim && current.value == reset {
                        return Ok(());
                    }
                    return Err(retry());
                }
                Err(_) => return Err(retry()),
            }
        }
    }

    fn body(&self) -> String {
        format!(
            "Refs #{}\n\n<!-- forge-task-{} -->",
            self.issue, self.marker
        )
    }

    async fn replay_tips(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        pr: u64,
        pull: &serde_json::Value,
    ) -> std::result::Result<(), axum::http::StatusCode> {
        record::begin_claim(
            hub,
            repo,
            pr,
            pull,
            self.confirmed_head.as_deref(),
            self.empty_opening.as_deref(),
        )
        .await?;
        for (index, head) in self.tips.iter().enumerate() {
            let observation = record::Observation::Claim { head, index };
            record::observe_cursor(hub, repo, pr, observation).await?;
        }
        Ok(())
    }
}

struct Ready<'a> {
    assignment: &'a Assignment,
    repo: &'a ForgejoForge,
    head: &'a str,
    base: &'a str,
}

struct Tracking<'a> {
    hub: &'a dyn Hub,
    pr: u64,
    verified_open: bool,
}

// Refused inputs are permanent. Transport, publication and ambiguous
// mutation outcomes are retried from a durable queue for this task.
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

// Keep only checked routing fields. A queued Ready must never inherit
// authority from a replacement assignment or a different repository.
#[derive(Serialize, Deserialize)]
struct Work {
    assignment: String,
    id: String,
    head: String,
    pr: Option<u64>,
}

fn assignment_id(ingress: &Ingress, row: &Assignment) -> String {
    let target = ingress
        .repos
        .values()
        .find(|r| r.repo == row.repo)
        .map(|r| (&r.api_base, &r.owner));
    digest(&(row, &ingress.main_branch, target))
}

fn checked<'a>(ingress: &'a Ingress, msg: &Message) -> Result<Option<(&'a Assignment, Work)>> {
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
        return Ok(None);
    };
    if let Some(parts) = &msg.env.seat_parts
        && !matches!(&parts.seat, Seat::Worker { role, repo, issue: task }
            if role == "impl" && repo == name && *task == issue)
    {
        return Err(refuse());
    }
    // The branch is optional in v1. The assignment names the branch, whose
    // live tip must be this head. A stated branch can only disagree.
    let branch = msg.body["branch"].as_str();
    if row.bridge != msg.env.sender
        || branch.is_some_and(|s| s != row.branch)
        || about.pr.is_some_and(|p| p == 0 || p == issue)
    {
        return Err(refuse());
    }
    Ok(Some((
        row,
        Work {
            assignment: assignment_id(ingress, row),
            id: msg.env.id.clone(),
            head: head.to_owned(),
            pr: about.pr,
        },
    )))
}

fn publication_error(status: axum::http::StatusCode) -> Handled {
    if status == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        Handled::Refused("whole Ready comparison exceeds the event limit".into())
    } else {
        retry()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Attempt {
    Delivery,
    Unskip,
}

impl Attempt {
    fn request(self, id: &str) -> String {
        match self {
            Self::Delivery => format!("ready:{id}"),
            Self::Unskip => record::unskip_request(id),
        }
    }
}

// The kit treats an error returned by an unskip as a final refusal.
// Keep the lease while identifying the delivery and any committed batch.
// The kit cancels the handler if its fenced hub loses that lease.
async fn lookup(hub: &dyn Hub, key: &str) -> Result<Option<Doc>> {
    loop {
        match hub.doc_get(key).await {
            Ok(doc) => return Ok(doc),
            Err(e) if super::read::transient_lookup(&e) => super::read::backoff(hub).await,
            Err(_) => return Err(retry()),
        }
    }
}

const BINDINGS: &str = "doc.forge.binding.";

fn binding_key(repo: &str, issue: u64) -> String {
    format!("{BINDINGS}{}", digest(&(repo, issue)))
}

/// Every verified binding: the repository's full name, the pull request and its
/// issue. Also one whose assignment has left the settings.
pub(super) async fn bindings(hub: &dyn Hub) -> crate::Result<Vec<(String, u64, u64)>> {
    let unread = || invalid("could not read the task bindings");
    let mut bound = Vec::new();
    for key in hub.doc_keys(BINDINGS).await.map_err(|_| unread())? {
        let Some(doc) = hub.doc_get(&key).await.map_err(|_| unread())? else {
            continue;
        };
        let intent: Intent = serde_json::from_value(doc.value).map_err(|_| unread())?;
        if let Some(pr) = intent.pr {
            bound.push((intent.repository, pr, intent.issue));
        }
    }
    Ok(bound)
}

/// Whether the saved binding of this issue is verified, and with this pull request.
pub(super) async fn is_bound(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    pr: u64,
    issue: u64,
) -> std::result::Result<bool, hgl_ai_kit::HubError> {
    let doc = hub.doc_get(&binding_key(&repo.repo, issue)).await?;
    Ok(doc.is_some_and(|doc| {
        serde_json::from_value::<Intent>(doc.value).is_ok_and(|intent| {
            intent.repository == repo.full(&repo.repo)
                && intent.issue == issue
                && intent.pr == Some(pr)
        })
    }))
}

// Publication commits after the PR binding. Use the original task only
// to locate its cursor, and finish only this leased message's batch.
// No live assignment or provider read is required to replay saved facts.
async fn resume_unskip(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<bool> {
    let about = msg.env.about.as_ref().ok_or_else(refuse)?;
    let repo = about.repo.as_deref().ok_or_else(refuse)?;
    let issue = about.issue.ok_or_else(refuse)?;
    let Some(saved) = lookup(hub, &binding_key(repo, issue)).await? else {
        return Ok(false);
    };
    let intent: Intent = serde_json::from_value(saved.value).map_err(|_| retry())?;
    let Some(pr) = intent.pr else {
        return Ok(false);
    };
    // The ordinary delivery can commit before the deferral write fails.
    // Either attempt may already have a receipt, including after startup.
    let pending = record::key(repo, pr);
    for attempt in [Attempt::Unskip, Attempt::Delivery] {
        if ingress
            .finish_request(hub, &pending, &attempt.request(&msg.env.id))
            .await
            .map_err(publication_error)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn apply(
    ingress: &Ingress,
    hub: &dyn Hub,
    row: &Assignment,
    work: &Work,
    attempt: Attempt,
    mut held: Option<&mut queue::Held<'_>>,
) -> Result<()> {
    let _task = row.serial.lock().await;
    if work.assignment != assignment_id(ingress, row) {
        return Err(refuse());
    }
    let name = &row.repo;
    let issue = row.issue;
    let head = work.head.as_str();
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
    let key = binding_key(name, issue);
    let full = repo.full(name);
    let saved = match attempt {
        Attempt::Unskip => lookup(hub, &key).await?,
        Attempt::Delivery => hub.doc_get(&key).await.map_err(|_| retry())?,
    };
    let (mut intent, mut revision) = match saved {
        Some(doc) => {
            let intent: Intent = serde_json::from_value(doc.value).map_err(|_| retry())?;
            if intent.refused.contains(&work.id) {
                return Err(Handled::Refused("Ready was previously refused".into()));
            }
            if intent.repository != full
                || intent.issue != issue
                || intent.branch != row.branch
                || intent.base != ready.base
                || intent.writer_id != row.writer_id
                || intent
                    .pr
                    .or(intent.created)
                    .zip(work.pr)
                    .is_some_and(|(a, b)| a != b)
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
                unsent: true,
                refused: BTreeSet::new(),
                created: None,
                pr: None,
                confirmed_head: None,
                empty_opening: None,
                tips: Vec::new(),
            },
            None,
        ),
    };
    let request = attempt.request(&work.id);
    // Save exact tips on the claim before PR discovery can fail.
    // They affect a PR only after ownership verification.
    let known = intent.pr.or(intent.created);
    let tracking = if !intent.unsent && intent.pr.is_none() {
        let tip = row.branch_tip(repo).await?;
        if intent.tips.last() != Some(&tip) {
            intent.tips.push(tip);
            let prior = revision.ok_or_else(retry)?;
            revision = Some(
                hub.doc_update(&key, json!(intent), prior)
                    .await
                    .map_err(|_| retry())?,
            );
        }
        let pr = ready.branch_pr().await?.ok_or_else(retry)?;
        if pr == issue || known.or(work.pr).is_some_and(|p| p != pr) {
            return Err(refuse());
        }
        Some(pr)
    } else {
        known
    };
    let base = if let Some(pr) = tracking {
        let pending = record::key(name, pr);
        let _guard = ingress.lock(&pending).await;
        if attempt == Attempt::Delivery
            && record::completed(hub, &ingress.risk, &pending, &request)
                .await
                .map_err(|_| retry())?
        {
            return Ok(());
        }
        record::resume(hub, &ingress.risk, &pending)
            .await
            .map_err(|_| retry())?;
        let verifying_claim = intent.pr.is_none();
        if verifying_claim {
            let pull = ready.current(&intent, pr).await?;
            intent
                .replay_tips(hub, repo, pr, &pull)
                .await
                .map_err(|_| retry())?;
            let indexed = crate::sha_at(&pull, "/head/sha").ok_or_else(retry)?;
            if intent.tips.last().map(String::as_str) != Some(indexed) {
                record::observe_cursor(hub, repo, pr, record::Observation::Index(&pull))
                    .await
                    .map_err(|_| retry())?;
            }
        }
        let tracking = Tracking {
            hub,
            pr,
            verified_open: verifying_claim,
        };
        ready.live(Some(tracking)).await?
    } else {
        ready.live(None).await?
    };

    let files = repo
        .compare_files(name, &base, head)
        .await
        .map_err(|err| match err {
            crate::Error::PageLimit(_) => {
                Handled::Refused("Ready comparison exceeds the page limit".into())
            }
            crate::Error::IncompleteComparison(_)
            | crate::Error::Invalid(_)
            | crate::Error::ResponseTooLarge => {
                Handled::Refused("cannot prove a whole Ready comparison".into())
            }
            _ => retry(),
        })?;
    if files.is_empty() || !files.iter().all(|p| row.owns(p)) {
        return Err(refuse());
    }

    record::check_binding(hub, name, issue, head, &files).map_err(publication_error)?;

    let existing = ready.branch_pr().await?;
    let (number, revision) = match revision {
        // An empty all-states listing cannot prove non-creation.
        Some(r) if !intent.unsent => (existing.ok_or_else(retry)?, r),
        prior => {
            if existing.is_some()
                || work.pr.is_some()
                || intent.created.is_some()
                || intent.pr.is_some()
            {
                return Err(refuse());
            }
            ready.check_create(&intent, &base).await?;
            // A skip between the claim and the outcome of the POST would
            // leave the claim spent with no proof of what was created.
            if let Some(held) = held.as_deref_mut() {
                held.writing().await?;
            }
            let available = match prior {
                Some(revision) => revision,
                None => hub
                    .doc_create(&key, json!(intent))
                    .await
                    .map_err(|_| retry())?,
            };
            intent.unsent = false;
            let claim = hub
                .doc_update(&key, json!(intent), available)
                .await
                .map_err(|_| retry())?;
            match ready.open(&mut intent, &base).await {
                Ok(()) => (),
                Err(provider::OpenFailure::Uncertain) => return Err(retry()),
                Err(provider::OpenFailure::NotCreated(reason)) => {
                    if matches!(reason, Handled::Refused(_)) {
                        intent.refused.insert(work.id.clone());
                    }
                    intent.restore(hub, &key, claim).await?;
                    return Err(reason);
                }
            }
            let saved = hub
                .doc_update(&key, json!(intent), claim)
                .await
                .map_err(|_| retry())?;
            if let Some(held) = held.as_deref_mut() {
                held.written().await?;
            }
            if intent.confirmed_head.is_none() {
                return Err(retry());
            }
            (ready.branch_pr().await?.ok_or_else(retry)?, saved)
        }
    };
    if number == issue
        || tracking.or(intent.created).is_some_and(|p| p != number)
        || work.pr.is_some_and(|p| p != number)
    {
        return Err(refuse());
    }

    // A webhook may already have published the unbound PR. Serialize
    // this fresh, supplemental snapshot with webhook and startup reads.
    let pending = record::key(name, number);
    let guard = ingress.lock(&pending).await;
    ingress.pulls.due(name, number, hub.clock().now());
    record::resume(hub, &ingress.risk, &pending)
        .await
        .map_err(|_| retry())?;
    let pull = ready.current(&intent, number).await?;
    if tracking.is_none() {
        intent
            .replay_tips(hub, repo, number, &pull)
            .await
            .map_err(|_| retry())?;
    }
    // A different SHA may be an intervening update, even when both
    // exact reads agree. Preserve it before the second read can fail.
    let indexed = crate::sha_at(&pull, "/head/sha").ok_or_else(retry)?;
    if indexed != head {
        record::observe_cursor(hub, repo, number, record::Observation::Index(&pull))
            .await
            .map_err(|_| retry())?;
    }
    let tracking = Tracking {
        hub,
        pr: number,
        verified_open: true,
    };
    if ready.live(Some(tracking)).await? != base || pull["base"]["sha"] != base || indexed != head {
        return Err(retry());
    }
    let observation = record::Observation::Snapshot {
        pull: &pull,
        assigned: true,
    };
    let (moved, progress) = record::observe_cursor(hub, repo, number, observation)
        .await
        .map_err(|_| retry())?;
    // No attempt with another task ends well from here. A binding that is saved
    // already can be one whose answer was lost.
    let binding = ingress
        .risk
        .bind(hub, name, number, issue)
        .await
        .map_err(|_| retry())?;
    if intent.pr.is_none() {
        intent.pr = Some(number);
        intent.tips.clear();
        hub.doc_update(&key, json!(intent), revision)
            .await
            .map_err(|_| retry())?;
    }
    drop(binding);
    let sync::Position {
        push: position,
        updates,
        anchor,
    } = sync::current_position(repo, number, &pull, &progress, moved, None)
        .await
        .map_err(|_| retry())?;
    let fact = if moved {
        ForgeFact::PullRequestSynchronized {
            push: position.ok_or_else(retry)?,
        }
    } else {
        ForgeFact::PullRequestOpened
    };
    let mut snapshot = fact
        .into_event(name, Some(number), Some(head))
        .map_err(|_| retry())?;
    snapshot.binding = Some(Binding {
        issue,
        files,
        position,
        updates,
        anchor,
    });
    // Include the current labels and thread count in the same ordered batch.
    let payload = json!({"pull_request":pull});
    let events = ingress
        .observations(repo, Delivery::PullLabel, &payload, None, vec![snapshot])
        .await
        .map_err(|_| retry())?;
    if let Some(held) = held {
        held.writing().await?;
    }
    let result = record::publish(hub, &ingress.risk, repo, events, &payload, Some(&request)).await;
    drop(guard);
    if attempt == Attempt::Unskip
        && result == Err(axum::http::StatusCode::SERVICE_UNAVAILABLE)
        && ingress
            .finish_request(hub, &pending, &request)
            .await
            .map_err(publication_error)?
    {
        return Ok(());
    }
    result.map_err(publication_error)
}

#[cfg(test)]
pub(super) async fn attempt(ingress: &Ingress, msg: &Message) -> Handled {
    match checked(ingress, msg) {
        Ok(Some((row, work))) => apply(
            ingress,
            ingress.hub.as_ref(),
            row,
            &work,
            Attempt::Delivery,
            None,
        )
        .await
        .err()
        .unwrap_or(Handled::Done),
        Ok(None) => Handled::Done,
        Err(result) => result,
    }
}

#[cfg(test)]
pub(super) fn slot_for_test(ingress: &Ingress, msg: &Message) -> serde_json::Value {
    json!(checked(ingress, msg).unwrap().unwrap().1)
}
