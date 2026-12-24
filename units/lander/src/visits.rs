//! The visit of each pull request's source branch, and how far EVT had come
//! when the lander first saw it (#2962). A branch that left a commit and came
//! back is at another visit, even where no event says so. Evidence counts for
//! a visit only if the hub stored it after that place.
use crate::queue;
use anyhow::{Context, Result};
use hgl_ai_kit::{Hub, HubError, Message, Revision, Time, hub::StreamState};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

const PULLS: &str = "evt.forge.pr";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    visit: String,
    /// The EVT tail, read after the receiver named the visit.
    after: u64,
    /// When the hub made that EVT. In another one the places mean nothing.
    made: Time,
    /// The newest place that told of the head when the receiver was asked.
    told: u64,
}

pub struct Visits {
    hub: Arc<dyn Hub>,
    name: String,
    seen: BTreeMap<u64, Seen>,
    revision: Option<Revision>,
}

impl Visits {
    pub async fn load(hub: Arc<dyn Hub>, repo: &str) -> Result<Self> {
        let name = format!("doc.lander.visits.{}", queue::token(repo)?);
        let doc = hub.doc_get(&name).await?;
        let (seen, revision) = match doc {
            Some(d) => (
                serde_json::from_value(d.value["seen"].clone()).context("invalid visits")?,
                Some(d.revision),
            ),
            None => (BTreeMap::new(), None),
        };
        Ok(Self {
            hub,
            name,
            seen,
            revision,
        })
    }

    /// The EVT of now: when it was made, and its last place.
    pub async fn evt(&self) -> Result<StreamState> {
        Ok(self.hub.stream_state(PULLS).await?)
    }

    /// Whether the receiver was asked since this place of `evt` told of the
    /// head.
    pub fn knows(&self, pr: u64, told: u64, evt: &StreamState) -> bool {
        let seen = self.seen.get(&pr);
        seen.is_some_and(|s| s.told >= told && s.made == evt.created)
    }

    /// The place after which evidence counts for `visit`, which the receiver
    /// has just named. It is saved before it is used.
    pub async fn note(&mut self, pr: u64, visit: &str, told: u64) -> Result<u64> {
        let evt = self.evt().await?;
        let old = self.seen.get(&pr);
        let old = old.filter(|s| s.visit == visit && s.made == evt.created);
        if let Some(old) = old.filter(|s| s.told >= told) {
            return Ok(old.after);
        }
        let after = old.map_or(evt.last, |old| old.after);
        let mut seen = self.seen.clone();
        let new = Seen {
            visit: visit.to_owned(),
            after,
            made: evt.created,
            told,
        };
        seen.insert(pr, new);
        self.save(seen).await?;
        Ok(after)
    }

    /// The pull requests with a visit.
    pub fn pulls(&self) -> Vec<u64> {
        self.seen.keys().copied().collect()
    }

    /// Forget the pull requests that are over.
    pub async fn forget(&mut self, over: impl Fn(u64) -> bool) -> Result<()> {
        if !self.seen.keys().any(|pr| over(*pr)) {
            return Ok(());
        }
        let mut seen = self.seen.clone();
        seen.retain(|pr, _| !over(*pr));
        Ok(self.save(seen).await?)
    }

    /// An error can hide a write that was stored: load again after one.
    async fn save(&mut self, seen: BTreeMap<u64, Seen>) -> Result<(), HubError> {
        let value = json!({"seen": seen});
        let revision = match self.revision {
            Some(r) => self.hub.doc_update(&self.name, value, r).await?,
            None => self.hub.doc_create(&self.name, value).await?,
        };
        self.revision = Some(revision);
        self.seen = seen;
        Ok(())
    }
}

/// A pull request's repository and number.
pub type Name = (String, u64);

/// What Forge's events tell of one pull request. It can be added up from parts
/// of the events in any order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pull {
    /// The newest place that told of its head or its end, and whether it is
    /// open there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<(u64, bool)>,
    /// The first read, for one that was open before the hub was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<u64>,
    /// The newest place that named its task, and the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<(u64, u64)>,
}

impl Pull {
    pub fn of(m: &Message) -> Option<(Name, Self)> {
        let a = m.env.about.as_ref()?;
        if m.env.sender != "forge" || m.env.kind != PULLS {
            return None;
        }
        let name = (a.repo.clone()?, a.pr?);
        let seq = m.place.seq;
        let (head, read) = match m.body["kind"].as_str() {
            Some("pull-request-closed" | "pull-request-merged") => (Some((seq, false)), None),
            Some("pull-request-opened" | "pull-request-synchronized") => (Some((seq, true)), None),
            Some("pull-request-read") => (None, Some(seq)),
            _ => (None, None),
        };
        let task = a.issue.map(|task| (seq, task));
        Some((name, Self { head, read, task }))
    }

    pub fn add(&mut self, other: &Self) {
        self.head = self.head.max(other.head);
        self.read = self.read.into_iter().chain(other.read).min();
        self.task = self.task.max(other.task);
    }

    /// The task that was named last.
    pub fn task(&self) -> Option<u64> {
        self.task.map(|(_, task)| task)
    }

    /// The newest place that told of its head, `Some(None)` if it is over.
    pub fn told(&self) -> Option<Option<u64>> {
        match self.head {
            Some((at, open)) => Some(open.then_some(at)),
            None => self.read.map(Some),
        }
    }
}

/// Whether the source branch left this head after an EVT place and was pushed
/// to it again since. `facts` come in the order of their places. A copy of an
/// earlier push is no new one.
pub fn came_back<'a>(
    facts: impl Iterator<Item = &'a Message>,
    (repo, pr, head): (&str, u64, &str),
    after: u64,
) -> bool {
    let (mut left, mut newest) = (false, 0);
    for m in facts {
        let Some(a) = &m.env.about else { continue };
        let (Some(at), "forge", PULLS) = (a.head.as_deref(), &*m.env.sender, &*m.env.kind) else {
            continue;
        };
        if a.repo.as_deref() != Some(repo) || a.pr != Some(pr) {
            continue;
        }
        let push = m.body["push"].as_u64();
        if push.is_some_and(|n| n <= newest) {
            continue;
        }
        newest = push.unwrap_or(newest);
        if m.place.seq <= after {
            continue;
        }
        if at != head {
            left = true;
        } else if left && push.is_some() {
            return true;
        }
    }
    false
}

/// The EVT place of the push that last brought the source branch back to this
/// head, or 0 if it never left it: as `returned` in units/coordinator/src/pull.rs.
/// `facts` come in the order of their places.
pub(crate) fn returned<'a>(
    facts: impl Iterator<Item = &'a Message>,
    (repo, pr, head): (&str, u64, &str),
) -> u64 {
    let (mut been, mut left, mut newest, mut back) = (false, false, 0, 0);
    for m in facts {
        let Some(a) = &m.env.about else { continue };
        if m.env.sender != "forge"
            || m.env.kind != PULLS
            || a.repo.as_deref() != Some(repo)
            || a.pr != Some(pr)
        {
            continue;
        }
        // A copy of an earlier push moves nothing.
        let push = m.body["push"].as_u64();
        if push.is_some_and(|n| n <= newest) {
            continue;
        }
        newest = push.unwrap_or(newest);
        if a.head.as_deref() == Some(head) {
            if left && push.is_some() {
                (left, back) = (false, m.place.seq);
            }
            been = true;
        } else if a.head.is_some() || push.is_some() {
            // A push that names no head went elsewhere too.
            left = been;
        }
    }
    back
}

#[cfg(test)]
mod tests;
