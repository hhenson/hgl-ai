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
    /// The repository whose release event created this wish.
    pub from: String,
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

async fn set_slot<T: Clone>(
    hub: &dyn Hub,
    repo: &str,
    slot: impl Fn(&mut Wants) -> &mut Option<T>,
    value: T,
    keep_old: impl Fn(&T, &T) -> bool,
) -> Result<()> {
    update(hub, repo, |wants| {
        let target = slot(wants);
        if target.as_ref().is_some_and(|old| keep_old(old, &value)) {
            return false;
        }
        *target = Some(value.clone());
        true
    })
    .await
}

async fn clear_slot<T>(
    hub: &dyn Hub,
    repo: &str,
    slot: impl Fn(&mut Wants) -> &mut Option<T>,
    matches: impl Fn(&T) -> bool,
) -> Result<()> {
    update(hub, repo, |wants| {
        let target = slot(wants);
        if target.as_ref().is_some_and(&matches) {
            *target = None;
            true
        } else {
            false
        }
    })
    .await
}

/// What is wanted for `repo` now.
pub async fn read(hub: &dyn Hub, repo: &str) -> Result<Wants> {
    Ok(read_at(hub, &key(repo)?).await?.0)
}

/// Record a due-check wish from `evt.scheduler.tick`. A redelivered or older tick changes nothing.
pub async fn set_due(hub: &dyn Hub, repo: &str, due: Due) -> Result<()> {
    set_slot(
        hub,
        repo,
        |wants| &mut wants.due,
        due,
        |old, new| old.id == new.id || old.until > new.until,
    )
    .await
}

/// Record a follow-check wish from `evt.release.published`. A redelivered event or an older
/// publication from the same source repository changes nothing; a wish from a different source
/// replaces a stale one after a list change.
pub async fn set_after(hub: &dyn Hub, repo: &str, after: After) -> Result<()> {
    set_slot(
        hub,
        repo,
        |wants| &mut wants.after,
        after,
        |old, new| old.id == new.id || (old.from == new.from && old.at > new.at),
    )
    .await
}

/// Clear the due-check wish `id`, leaving a newer tick in place.
pub async fn clear_due(hub: &dyn Hub, repo: &str, id: &str) -> Result<()> {
    clear_slot(hub, repo, |wants| &mut wants.due, |old| old.id == id).await
}

/// Clear the follow-check wish `id`, leaving a newer release in place.
pub async fn clear_after(hub: &dyn Hub, repo: &str, id: &str) -> Result<()> {
    clear_slot(hub, repo, |wants| &mut wants.after, |old| old.id == id).await
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use hgl_ai_kit::hub::memory::MemoryHub;

    use super::*;

    #[tokio::test]
    async fn set_after_only_compares_age_within_the_same_source() {
        let (bus, _clock) = MemoryHub::scripted();
        let hub = bus.connect("release");
        let now = hub.clock().now();
        let until = now + Duration::hours(1);

        // Pending newer publication from the previous source repository.
        set_after(
            &hub,
            "hgl-compiler",
            After {
                id: "old-pub".into(),
                from: "old-source".into(),
                at: now + Duration::minutes(10),
                until,
            },
        )
        .await
        .unwrap();

        // A delayed event from a different source replaces the stale wish from the old source.
        set_after(
            &hub,
            "hgl-compiler",
            After {
                id: "new-pub".into(),
                from: "hgraph".into(),
                at: now,
                until,
            },
        )
        .await
        .unwrap();
        let saved = read(&hub, "hgl-compiler").await.unwrap().after.unwrap();
        assert_eq!(saved.id, "new-pub");
        assert_eq!(saved.from, "hgraph");

        // An older event from the same source does not overwrite the newer one.
        set_after(
            &hub,
            "hgl-compiler",
            After {
                id: "earlier-same".into(),
                from: "hgraph".into(),
                at: now - Duration::minutes(5),
                until,
            },
        )
        .await
        .unwrap();
        let saved = read(&hub, "hgl-compiler").await.unwrap().after.unwrap();
        assert_eq!(saved.id, "new-pub");
    }
}
