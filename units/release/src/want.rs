//! Wishes to start a release run from events (`evt.scheduler.tick` and `evt.release.published`),
//! until the start drive beside the messages acts on them (hgl-ai#7950). The event handler writes
//! the wish to `doc.release.want.REPO` and returns without fetching the forge or reading GitHub,
//! so `health` and later commands do not wait for those reads and a restart loses no wish. No
//! other unit reads it.

use anyhow::Result;
use hgl_ai_kit::{Hub, HubError, Time, hub::Revision, key_token};
use serde::{Deserialize, Serialize};
use serde_json::json;

const PREFIX: &str = "doc.release.want.";

/// A wish from the schedule `release-prepare`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Due {
    pub id: String,
    pub until: Time,
}

/// A wish from `evt.release.published` of the repository that this one follows.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct After {
    pub id: String,
    pub at: Time,
    pub until: Time,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Wants {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<Due>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<After>,
}

fn key(repo: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("{PREFIX}{repo}"))
}

async fn read_at(hub: &dyn Hub, key: &str) -> Result<(Wants, Option<Revision>)> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok((Wants::default(), None));
    };
    let wants = serde_json::from_value(doc.value).unwrap_or_else(|_| {
        tracing::warn!(%key, "it cannot be read, so nothing in it counts");
        Wants::default()
    });
    Ok((wants, Some(doc.revision)))
}

async fn update(hub: &dyn Hub, repo: &str, mut edit: impl FnMut(&mut Wants) -> bool) -> Result<()> {
    let key = key(repo)?;
    loop {
        let (mut wants, revision) = read_at(hub, &key).await?;
        if !edit(&mut wants) {
            return Ok(());
        }
        let written = match revision {
            None => hub.doc_create(&key, json!(wants)).await,
            Some(revision) => hub.doc_update(&key, json!(wants), revision).await,
        };
        match written {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// What is wanted for `repo` now.
pub async fn read(hub: &dyn Hub, repo: &str) -> Result<Wants> {
    Ok(read_at(hub, &key(repo)?).await?.0)
}

/// Record a due-check wish from `evt.scheduler.tick`. A redelivered or older tick changes nothing.
pub async fn set_due(hub: &dyn Hub, repo: &str, due: Due) -> Result<()> {
    update(hub, repo, |wants| {
        if wants
            .due
            .as_ref()
            .is_some_and(|old| old.id == due.id || old.until > due.until)
        {
            return false;
        }
        wants.due = Some(due.clone());
        true
    })
    .await
}

/// Record a follow-check wish from `evt.release.published`. A redelivered or older release changes
/// nothing.
pub async fn set_after(hub: &dyn Hub, repo: &str, after: After) -> Result<()> {
    update(hub, repo, |wants| {
        if wants
            .after
            .as_ref()
            .is_some_and(|old| old.id == after.id || old.at > after.at)
        {
            return false;
        }
        wants.after = Some(after.clone());
        true
    })
    .await
}

/// Clear the due-check wish `id`, leaving a newer tick in place.
pub async fn clear_due(hub: &dyn Hub, repo: &str, id: &str) -> Result<()> {
    update(hub, repo, |wants| {
        if wants.due.as_ref().is_some_and(|old| old.id == id) {
            wants.due = None;
            true
        } else {
            false
        }
    })
    .await
}

/// Clear the follow-check wish `id`, leaving a newer release in place.
pub async fn clear_after(hub: &dyn Hub, repo: &str, id: &str) -> Result<()> {
    update(hub, repo, |wants| {
        if wants.after.as_ref().is_some_and(|old| old.id == id) {
            wants.after = None;
            true
        } else {
            false
        }
    })
    .await
}
