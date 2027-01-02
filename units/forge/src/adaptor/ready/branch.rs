//! `doc.forge.branch.v1`: the branch claimed by the forge adaptor for one task,
//! and its pull request where known. Private `doc.forge.binding.*` is written
//! first and this public document second; startup reconciles every saved claim.
use super::refused::{Cause, Refusal};
use super::{Attempt, Hub, IMPL, Ingress, Intent, Ready, Result, Stop, branch_ok, hub_away};
use hgl_ai_kit::{HubError, hub::is_repo, key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const PREFIX: &str = "doc.forge.branch.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Document {
    repo: String,
    issue: u64,
    branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pr: Option<u64>,
    life: u64,
}

pub(super) fn key(repo: &str, issue: u64) -> std::result::Result<String, String> {
    Ok(format!("{PREFIX}{}.{issue}", key_token(repo)?))
}

fn document(repo: &str, main_branch: &str, intent: &Intent) -> Option<Value> {
    if !intent.is_active()
        || !is_repo(repo)
        || intent.issue == 0
        || !branch_ok(&intent.branch)
        || intent.branch == main_branch
    {
        return None;
    }
    let pr = intent
        .pr
        .or(intent.created)
        .filter(|&pr| pr > 0 && pr != intent.issue);
    Some(json!(Document {
        repo: repo.to_owned(),
        issue: intent.issue,
        branch: intent.branch.clone(),
        pr,
        life: intent.life,
    }))
}

/// Synchronize `doc.forge.branch.<repo>.<issue>` with `intent` by revision.
pub(super) async fn sync_once(
    hub: &dyn Hub,
    repo: &str,
    main_branch: &str,
    intent: &Intent,
) -> std::result::Result<(), HubError> {
    let key = key(repo, intent.issue).map_err(HubError::Invalid)?;
    let wanted = document(repo, main_branch, intent);
    loop {
        match (hub.doc_get(&key).await?, wanted.as_ref()) {
            (None, None) => return Ok(()),
            (Some(doc), None) => match hub.doc_delete(&key, doc.revision).await {
                Ok(()) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(err) => return Err(err),
            },
            (None, Some(value)) => match hub.doc_create(&key, value.clone()).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(err) => return Err(err),
            },
            (Some(doc), Some(value)) if doc.value == *value => return Ok(()),
            (Some(doc), Some(value)) => {
                match hub.doc_update(&key, value.clone(), doc.revision).await {
                    Ok(_) => return Ok(()),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

/// Synchronize during a Ready attempt. An unskip retries transient hub errors
/// under its lease rather than turning them into a final refusal.
pub(super) async fn sync(
    hub: &dyn Hub,
    repo: &str,
    main_branch: &str,
    intent: &Intent,
    attempt: Attempt,
) -> Result<()> {
    loop {
        match sync_once(hub, repo, main_branch, intent).await {
            Ok(()) => return Ok(()),
            Err(e) if attempt == Attempt::Unskip && super::super::read::transient_lookup(&e) => {
                super::super::read::backoff(hub).await;
            }
            Err(_) => return Err(hub_away()),
        }
    }
}

/// The refusal of a Ready on another branch than the task's active claim, whose pull
/// request is not closed. The worker's bridge mends it where nothing else is wrong with
/// it. The coordinator hands such a refusal to nobody, so any other stays the operator's.
pub(super) async fn wrong(
    ingress: &Ingress,
    hub: &dyn Hub,
    key: &str,
    ready: &Ready<'_>,
    intent: &Intent,
) -> Result<Stop> {
    let work = ready.work;
    let line = format!(
        "the task's branch is {}, not {}",
        intent.branch, work.branch
    );
    let own = intent.pr.or(intent.created);
    // The bridge mends an implementor's Ready only.
    let mut mends = work.worker == IMPL
        && intent.repository == ready.repo.full(&work.repo)
        && intent.issue == work.issue
        && intent.base == ready.base
        && intent.writer_id == ready.row.writer_id
        && own.zip(work.pr).is_none_or(|(own, named)| own == named)
        && document(&work.repo, ready.base, intent).is_some();
    if mends {
        // The Ready's branch can be another task's.
        let asked = ready.claim(Vec::new());
        mends = match ingress.claims.is_free(hub, key, &asked).await {
            Ok(()) => true,
            Err(Stop::Refused(_)) => false,
            Err(e) => return Err(e),
        };
    }
    Ok(Stop::Refused(if mends {
        let line = format!("{line}: the service will mend the clean copy and send the Ready again");
        Refusal::new(Cause::Branch, line).expecting(&intent.branch)
    } else {
        Refusal::new(Cause::Branch, format!("{line}: push the work there"))
    }))
}

fn bare_repo<'a>(ingress: &Ingress, binding_key: &str, intent: &'a Intent) -> Option<&'a str> {
    let (owner, repo) = intent.repository.split_once('/')?;
    if !is_repo(owner) || !is_repo(repo) || intent.issue == 0 {
        return None;
    }
    if super::binding_key(repo, intent.issue) != binding_key {
        return None;
    }
    let own_owner = ingress
        .repos
        .values()
        .next()
        .is_some_and(|r| r.owner == owner);
    own_owner.then_some(repo)
}

/// Backfill or repair `doc.forge.branch.<repo>.<issue>` from a saved claim on startup.
pub(super) async fn reconcile(
    ingress: &Ingress,
    binding_key: &str,
    intent: &Intent,
) -> crate::Result<()> {
    let Some(repo) = bare_repo(ingress, binding_key, intent) else {
        return Ok(());
    };
    let branch_key = key(repo, intent.issue).map_err(crate::invalid)?;
    ingress
        .recover("sync task branch", &branch_key, || {
            sync_once(ingress.hub.as_ref(), repo, &ingress.main_branch, intent)
        })
        .await
}
