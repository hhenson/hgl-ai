//! What the forge said of the issues of a released repository, until a look takes it
//! (hgl-ai#7487). A look can take minutes, and the event waits for none: it is written down
//! here, in `doc.release.heard.REPO`, and the next look takes all that is there, in the order of
//! the events. No other unit reads it.

use anyhow::Result;
use hgl_ai_kit::{Hub, HubError, Message, hub::Revision, key_token};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{doc, sources::wrong};

const PREFIX: &str = "doc.release.heard.";

/// How often one look tries to take away what it has taken.
const TRIES: u32 = 3;

/// What one event says, as far as it can matter to a release.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Said {
    /// Its place among the events.
    pub seq: u64,
    pub kind: String,
    pub number: u64,
    /// Whether the title makes it a P1. `None`: the event has no title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p1: Option<bool>,
    /// The labels that it names.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocker: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bug: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Heard {
    said: Vec<Said>,
}

fn key(repo: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("{PREFIX}{repo}"))
}

impl Said {
    /// `None`: it names no issue. `is_p1` judges a title, and the labels are those of a blocker
    /// and of a bug.
    pub fn of(msg: &Message, is_p1: fn(&str) -> bool, blocker: &str, bug: &str) -> Option<Self> {
        let body = &msg.body;
        let names = body["names"].as_array();
        let labelled = |label: &str| names.is_some_and(|n| n.iter().any(|n| n == label));
        Some(Self {
            seq: msg.place.seq,
            kind: body["kind"].as_str().unwrap_or_default().to_owned(),
            number: body["number"].as_u64()?,
            p1: body["title"].as_str().map(is_p1),
            blocker: labelled(blocker),
            bug: labelled(bug),
        })
    }
}

/// One that cannot be read is an error, and stays as it is: an issue that was closed since is in
/// no list of the forge, so nobody could say what was lost with it.
async fn read(hub: &dyn Hub, key: &str) -> Result<(Heard, Option<Revision>)> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok((Heard::default(), None));
    };
    let heard = serde_json::from_value(doc.value).map_err(|_| {
        wrong(format!(
            "{key}, what the forge said of issues, cannot be read. The start of a new run takes \
             it away"
        ))
    })?;
    Ok((heard, Some(doc.revision)))
}

/// Keep what an event says. One that is delivered again is kept once.
pub async fn keep(hub: &dyn Hub, repo: &str, said: &Said) -> Result<()> {
    let key = key(repo)?;
    loop {
        let (mut heard, revision) = read(hub, &key).await?;
        let at = heard.said.partition_point(|old| old.seq < said.seq);
        if heard.said.get(at).is_some_and(|old| old.seq == said.seq) {
            return Ok(());
        }
        heard.said.insert(at, said.clone());
        let written = match revision {
            None => hub.doc_create(&key, json!(heard)).await,
            Some(revision) => hub.doc_update(&key, json!(heard), revision).await,
        };
        match written {
            Ok(_) => return Ok(()),
            // A look took what was there, or another process wrote.
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// All that is there, in the order of the events.
pub async fn all(hub: &dyn Hub, repo: &str) -> Result<Vec<Said>> {
    Ok(read(hub, &key(repo)?).await?.0.said)
}

/// Take away a document that cannot be read, before a new run: that one begins with the forge's
/// own list.
pub async fn clear(hub: &dyn Hub, repo: &str) -> Result<()> {
    doc::clear_unread::<Heard>(hub, &key(repo)?).await
}

/// Where the document is, if nothing is there to be taken: for [`let_out`]. `Some(None)`: nothing was
/// ever said.
pub async fn quiet(hub: &dyn Hub, repo: &str) -> Result<Option<Option<Revision>>> {
    let (heard, at) = read(hub, &key(repo)?).await?;
    Ok(heard.said.is_empty().then_some(at))
}

/// Let a tag out, if nothing was said since [`quiet`] gave `at`. What an event says and the tag are
/// both written here, over the revision that was read, so one of them is first. An event that
/// comes second is too late for this release.
pub async fn let_out(hub: &dyn Hub, repo: &str, at: Option<Revision>) -> Result<bool> {
    let (key, none) = (key(repo)?, json!(Heard::default()));
    let written = match at {
        None => hub.doc_create(&key, none).await,
        Some(at) => hub.doc_update(&key, none, at).await,
    };
    match written {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Take away what a look has taken. What came meanwhile stays, and so does the document: one that
/// was deleted would look to [`let_out`] as if nothing had been said since. Each event that comes
/// first has it tried again, [`TRIES`] times in all. Then the conflict is the look's error, so
/// that events without an end do not hold the looks at the other repositories.
pub async fn taken(hub: &dyn Hub, repo: &str, taken: &[Said]) -> Result<()> {
    let key = key(repo)?;
    let mut tries = 1;
    loop {
        let (mut heard, revision) = read(hub, &key).await?;
        let Some(revision) = revision else {
            return Ok(());
        };
        heard.said.retain(|said| !taken.contains(said));
        match hub.doc_update(&key, json!(heard), revision).await {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) if tries < TRIES => tries += 1,
            Err(e) => return Err(e.into()),
        }
    }
}
