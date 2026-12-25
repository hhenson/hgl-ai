//! The visit of each pull request's source branch, and how far EVT had come
//! when the lander first saw it (#2962). A branch that left a commit and came
//! back is at another visit, even where no event says so. Evidence counts for
//! a visit only if the hub stored it after that place.
use crate::{queue, unread};
use anyhow::Result;
use hgl_ai_kit::{Hub, HubError, Message, Revision, Time, hub::StreamState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    /// Whether the lander knew no other visit of the pull request before. A
    /// record from before this field does not say, and counts as another.
    #[serde(default)]
    first: bool,
}

/// The receiver did not answer about a pull request: it is not open onto `main`, or its
/// source branch is gone. It is asked again once Forge tells of the head again, or of an
/// edit that can have moved the base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Refused {
    /// The newest place that told of the head when it was asked.
    told: u64,
    made: Time,
    /// Its row can be one of those that were lost: see [Unsure].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unsure: bool,
}

/// Rows were lost, and EVT had come this far then.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Unsure {
    made: Time,
    after: u64,
}

impl Unsure {
    fn at(evt: &StreamState) -> Self {
        Self {
            made: evt.created,
            after: evt.last,
        }
    }
}

pub struct Visits {
    hub: Arc<dyn Hub>,
    name: String,
    seen: BTreeMap<u64, Seen>,
    refused: BTreeMap<u64, Refused>,
    /// Until the lander has looked at every pull request told of by then, one without a row
    /// can have had an earlier visit.
    unsure: Option<Unsure>,
    revision: Option<Revision>,
    /// What the health check says of a document that was rebuilt.
    mended: Option<String>,
}

type Whole = (BTreeMap<u64, Seen>, BTreeMap<u64, Refused>, Option<Unsure>);

/// The document's rows and its `unsure`. `None`: a part of it cannot be read.
fn whole(value: &Value) -> Option<Whole> {
    let seen = serde_json::from_value(value["seen"].clone()).ok()?;
    let unsure = serde_json::from_value(value["unsure"].clone()).ok()?;
    // An earlier lander wrote none.
    let refused = match value.get("refused") {
        Some(rows) => serde_json::from_value(rows.clone()).ok()?,
        None => BTreeMap::new(),
    };
    Some((seen, refused, unsure))
}

impl Visits {
    /// Of a document that cannot be read, the rows that can stay. The others are noted anew,
    /// each as a visit that is not the first.
    pub async fn load(hub: Arc<dyn Hub>, repo: &str) -> Result<Self> {
        let name = format!("doc.lander.visits.{}", queue::token(repo)?);
        let doc = hub.doc_get(&name).await?;
        let mut visits = Self {
            hub,
            name,
            seen: BTreeMap::new(),
            refused: BTreeMap::new(),
            unsure: None,
            revision: doc.as_ref().map(|d| d.revision),
            mended: None,
        };
        let Some(doc) = doc else {
            return Ok(visits);
        };
        if let Some(read) = whole(&doc.value) {
            (visits.seen, visits.refused, visits.unsure) = read;
            return Ok(visits);
        }
        let kept = unread::keep(visits.hub.as_ref(), &doc).await?;
        visits.unsure = Some(Unsure::at(&visits.evt().await?));
        let rows = doc.value["seen"].as_object().into_iter().flatten();
        let seen: BTreeMap<u64, Seen> = rows
            .filter_map(|(pr, row)| {
                Some((pr.parse().ok()?, serde_json::from_value(row.clone()).ok()?))
            })
            .collect();
        visits.mended = Some(format!(
            "invalid visits: {} rows stay, the others are noted anew, and evidence from before \
             that no longer counts for those pull requests. The old value is in {kept}",
            seen.len()
        ));
        visits.save(seen).await?;
        Ok(visits)
    }

    /// The document that [Self::load] rebuilt, and what the health check says of it.
    pub(crate) fn mended(&self) -> Option<(&str, &str)> {
        Some((self.name.as_str(), self.mended.as_deref()?))
    }

    /// Each open pull request that EVT told of up to `through` of the EVT made at `made`,
    /// with no earlier EVT or gap missing, has its visit now. One that comes later is new.
    pub async fn sure(&mut self, whole: Option<(Time, u64)>) -> Result<()> {
        let Some(at) = self.unsure else {
            return Ok(());
        };
        let Some((made, through)) = whole else {
            return Ok(());
        };
        let evt = self.evt().await?;
        if at.made != made || evt.created != made || at.after > through {
            return Ok(());
        }
        self.unsure = None;
        Ok(self.save(self.seen.clone()).await?)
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

    /// Whether the receiver did not answer since this place of `evt` told of the head.
    pub fn refused(&self, pr: u64, told: u64, evt: &StreamState) -> bool {
        let row = self.refused.get(&pr);
        row.is_some_and(|r| r.told >= told && r.made == evt.created)
    }

    /// Whether an opening at `opened` proves that this pull request opened after
    /// the rebuild recorded in `self.unsure`, or nothing is unsure.
    fn opened_after(&self, opened: Option<(Time, u64)>, evt: &StreamState) -> bool {
        let Some(at) = self.unsure else {
            return true;
        };
        opened.is_some_and(|(made, seq)| made == evt.created && (made, seq) > (at.made, at.after))
    }

    /// Keep that the receiver does not answer about this pull request.
    /// `opened`: the EVT and place of its first opening, if known.
    pub async fn refuse(
        &mut self,
        pr: u64,
        told: u64,
        evt: &StreamState,
        opened: Option<(Time, u64)>,
    ) -> Result<()> {
        let unsure =
            !self.opened_after(opened, evt) || self.refused.get(&pr).is_some_and(|r| r.unsure);
        let made = evt.created;
        let row = Refused { told, made, unsure };
        self.refused.insert(pr, row);
        Ok(self.save(self.seen.clone()).await?)
    }

    /// The place after which evidence counts for `visit`, which the receiver
    /// has just named. It is saved before it is used. `opened`: the EVT and
    /// place of the pull request's first opening, if known.
    pub async fn note(
        &mut self,
        pr: u64,
        visit: &str,
        told: u64,
        opened: Option<(Time, u64)>,
    ) -> Result<u64> {
        let evt = self.evt().await?;
        // It answers now.
        let refused = self.refused.remove(&pr);
        let old = self.seen.get(&pr);
        let old = old.filter(|s| s.visit == visit && s.made == evt.created);
        if let Some(old) = old.filter(|s| s.told >= told && refused.is_none()) {
            return Ok(old.after);
        }
        let after = old.map_or(evt.last, |old| old.after);
        let unsure = !self.opened_after(opened, &evt) || refused.is_some_and(|r| r.unsure);
        let new = !unsure && !self.seen.contains_key(&pr);
        let first = old.map_or(new, |old| old.first);
        let mut seen = self.seen.clone();
        let new = Seen {
            visit: visit.to_owned(),
            after,
            made: evt.created,
            told: old.map_or(told, |old| old.told.max(told)),
            first,
        };
        seen.insert(pr, new);
        self.save(seen).await?;
        Ok(after)
    }

    /// The first EVT place that is proved to be of the noted visit. The lander
    /// saw another visit end by `after`, and cannot tell when: a push that was told
    /// of by then can be of a visit between the two. Of the first visit that it
    /// saw, only the events can say, and this is 0.
    pub fn began(&self, pr: u64) -> Option<u64> {
        let seen = self.seen.get(&pr)?;
        Some(if seen.first { 0 } else { seen.after + 1 })
    }

    /// The pull requests with a visit, and those that the receiver does not answer about.
    pub fn pulls(&self) -> Vec<u64> {
        self.seen
            .keys()
            .chain(self.refused.keys())
            .copied()
            .collect()
    }

    /// Forget the pull requests that are over.
    pub async fn forget(&mut self, over: impl Fn(u64) -> bool) -> Result<()> {
        if !self.pulls().into_iter().any(&over) {
            return Ok(());
        }
        self.refused.retain(|pr, _| !over(*pr));
        let mut seen = self.seen.clone();
        seen.retain(|pr, _| !over(*pr));
        Ok(self.save(seen).await?)
    }

    /// An error can hide a write that was stored: load again after one.
    async fn save(&mut self, seen: BTreeMap<u64, Seen>) -> Result<(), HubError> {
        let mut value = json!({"seen": seen});
        if !self.refused.is_empty() {
            value["refused"] = json!(self.refused);
        }
        if let Some(at) = self.unsure {
            value["unsure"] = json!(at);
        }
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
    /// The first place that opened this pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opened: Option<u64>,
    /// The first place of any pull-request event for this pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first: Option<u64>,
    /// Whether this pull request was closed or merged at any place in this copy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    closed: bool,
    /// The first read, for one that was open before the hub was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<u64>,
    /// The newest edit that can have moved its base: the receiver answers only about one
    /// that is open onto `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<u64>,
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
        let kind = m.body["kind"].as_str();
        let (head, read) = match kind {
            Some("pull-request-closed" | "pull-request-merged") => (Some((seq, false)), None),
            Some("pull-request-opened" | "pull-request-synchronized") => (Some((seq, true)), None),
            Some("pull-request-read") => (None, Some(seq)),
            _ => (None, None),
        };
        let edited = kind == Some("pull-request-edited") && m.body["base_changed"] != false;
        let pull = Self {
            head,
            opened: (kind == Some("pull-request-opened")).then_some(seq),
            first: Some(seq),
            closed: matches!(kind, Some("pull-request-closed" | "pull-request-merged")),
            read,
            base: edited.then_some(seq),
            task: a.issue.map(|task| (seq, task)),
        };
        Some((name, pull))
    }

    fn earliest(&self) -> Option<u64> {
        [
            self.first,
            self.opened,
            self.read,
            self.head.map(|(seq, _)| seq),
            self.base,
            self.task.map(|(seq, _)| seq),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn add(&mut self, other: &Self) {
        self.first = [self.earliest(), other.earliest()]
            .into_iter()
            .flatten()
            .min();
        self.head = self.head.max(other.head);
        self.opened = self.opened.into_iter().chain(other.opened).min();
        self.closed |= other.closed;
        self.read = self.read.into_iter().chain(other.read).min();
        self.base = self.base.max(other.base);
        self.task = self.task.max(other.task);
    }

    /// The place where this pull request was opened, if it was never closed in this copy
    /// and no earlier pull-request event preceded that opening.
    pub fn opened(&self) -> Option<u64> {
        (!self.closed)
            .then_some(self.opened?)
            .filter(|&at| self.earliest() == Some(at))
    }

    /// The task that was named last.
    pub fn task(&self) -> Option<u64> {
        self.task.map(|(_, task)| task)
    }

    /// The newest place that told of its head or its base, `Some(None)` if it is over. An
    /// edit alone does not say that it is open.
    pub fn told(&self) -> Option<Option<u64>> {
        let at = match self.head {
            Some((at, open)) => open.then_some(at),
            None => Some(self.read?),
        };
        Some(at.map(|at| at.max(self.base.unwrap_or(0))))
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

#[cfg(test)]
mod tests;
