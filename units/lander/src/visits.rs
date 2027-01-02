//! The visit of each pull request's source branch, its receiver move time and
//! how far EVT had come when the lander first saw it (#2962). A branch that
//! left a commit and came back is at another visit, even where no event says so.
use crate::{queue, unread};
use anyhow::Result;
use hgl_ai_kit::{Hub, HubError, Message, Revision, Time, hub::StreamState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const MAX_TRAIL: usize = 32;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved: Option<Time>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    timed: bool,
    #[serde(default, skip_serializing_if = "zero")]
    floor: u64,
    /// Consecutive receiver visits through this one, oldest first. An
    /// unobserved source, a stream change or a return cannot prove carry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    trail: Vec<(String, u64)>,
}

fn zero(n: &u64) -> bool {
    *n == 0
}

/// The receiver did not answer about a pull request. A local refusal lasts
/// until Forge reports the head or a possible base edit. Other rows only
/// carry uncertainty across a rebuild and never suppress a question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Refused {
    /// The newest place that told of the head when it was asked.
    told: u64,
    made: Time,
    /// Older rows could mean the entire repository was missing.
    /// Ask again before treating that refusal as local to this PR.
    #[serde(default)]
    local: bool,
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

    /// Each open pull request that EVT told of up to `through` has a visit or refusal now,
    /// where `through` is of an EVT with no earlier one lost and no gap up to it.
    /// Otherwise `unsure` stays set: a pre-existing pull request can still be silent.
    pub async fn sure(&mut self, through: Option<(Time, u64)>) -> Result<()> {
        let Some(at) = self.unsure else {
            return Ok(());
        };
        let Some((made, through)) = through else {
            return Ok(());
        };
        if at.made != made || at.after > through {
            return Ok(());
        }
        let evt = self.evt().await?;
        if at.made != evt.created {
            return Ok(());
        }
        self.unsure = None;
        Ok(self.save(self.seen.clone()).await?)
    }

    /// The EVT of now: when it was made, and its last place.
    pub async fn evt(&self) -> Result<StreamState> {
        Ok(self.hub.stream_state(PULLS).await?)
    }

    pub(crate) fn same_visit(&self, pr: u64, visit: &str) -> bool {
        self.seen.get(&pr).is_some_and(|s| s.visit == visit)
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
        row.is_some_and(|r| r.local && r.told >= told && r.made == evt.created)
    }

    /// A missing fork may have lost its visit in the rebuild. Save that
    /// fact with the write that clears `unsure` in [Self::sure]. Until
    /// then the saved global flag already protects a restart.
    pub(crate) fn missing_fork(&mut self, pr: u64, told: u64, evt: &StreamState) {
        if self.unsure.is_some() {
            let row = Refused {
                told,
                made: evt.created,
                local: false,
                unsure: true,
            };
            self.refused.insert(pr, row);
        }
    }

    /// Keep that the receiver does not answer about this pull request.
    pub async fn refuse(&mut self, pr: u64, told: u64, evt: &StreamState) -> Result<()> {
        let unsure = self.unsure.is_some() || self.refused.get(&pr).is_some_and(|r| r.unsure);
        let made = evt.created;
        let row = Refused {
            told,
            made,
            local: true,
            unsure,
        };
        self.refused.insert(pr, row);
        Ok(self.save(self.seen.clone()).await?)
    }

    /// The place after which evidence counts for `visit`, which the receiver
    /// has just named. It is saved before it is used.
    pub async fn note(&mut self, pr: u64, visit: &str, told: u64) -> Result<u64> {
        self.note_head(pr, visit, told, "", None).await
    }

    pub(crate) fn trail(&self, pr: u64) -> &[(String, u64)] {
        self.seen.get(&pr).map_or(&[], |s| &s.trail)
    }

    pub(crate) async fn note_head(
        &mut self,
        pr: u64,
        visit: &str,
        told: u64,
        head: &str,
        moved: Option<Time>,
    ) -> Result<u64> {
        self.note_observed(pr, visit, told, head, moved, None).await
    }

    /// A formation has already checked the stream identity. An unchanged
    /// visit needs no new cutoff. Always take a live tail for a new visit.
    pub(crate) async fn note_observed(
        &mut self,
        pr: u64,
        visit: &str,
        told: u64,
        head: &str,
        moved: Option<Time>,
        made: Option<Time>,
    ) -> Result<u64> {
        let (created, tail) = match self.seen.get(&pr) {
            Some(old)
                if Some(old.made) == made
                    && old.visit == visit
                    && old.trail.last().is_some_and(|(h, _)| h == head) =>
            {
                (old.made, old.after)
            }
            _ => {
                let evt = self.evt().await?;
                (evt.created, evt.last)
            }
        };
        // It answers now.
        let refused = self.refused.remove(&pr);
        let prior = self.seen.get(&pr);
        let old = prior.filter(|s| {
            s.visit == visit
                && s.made == created
                && (head.is_empty() || s.trail.last().is_none_or(|(h, _)| h == head))
        });
        let timed = moved.is_some();
        let prior_evt = prior.filter(|s| s.made == created);
        let floor = prior_evt.map_or(0, |s| {
            let earlier = if old.is_none() && !s.timed {
                s.after
            } else if s.moved.is_none() {
                s.trail.iter().rev().nth(1).map_or(0, |(_, after)| *after)
            } else {
                0
            };
            s.floor.max(earlier)
        });
        let moved = prior.and_then(|s| s.moved).max(moved);
        if let Some(old) = old.filter(|s| {
            s.told >= told
                && refused.is_none()
                && s.timed == timed
                && s.moved == moved
                && s.floor == floor
                && (head.is_empty() || s.trail.last().is_some_and(|(h, _)| h == head))
        }) {
            return Ok(old.after);
        }
        let after = old.map_or(tail, |old| old.after);
        let unsure = self.unsure.is_some() || refused.is_some_and(|r| r.unsure);
        let new = !unsure && !self.seen.contains_key(&pr);
        let first = old.map_or(new, |old| old.first);
        let mut seen = self.seen.clone();
        let mut trail = self
            .seen
            .get(&pr)
            .filter(|s| s.made == created)
            .map(|s| s.trail.clone())
            .unwrap_or_default();
        if head.is_empty() {
            trail.clear();
        } else if old.is_none() || trail.last().is_none_or(|(h, _)| h != head) {
            if old.is_some() || trail.iter().any(|(h, _)| h == head) {
                trail.clear();
            }
            trail.push((head.to_owned(), after));
        }
        let new = Seen {
            trail,
            visit: visit.to_owned(),
            after,
            made: created,
            told: old.map_or(told, |old| old.told.max(told)),
            first,
            timed,
            moved,
            floor,
        };
        seen.insert(pr, new);
        self.save(seen).await?;
        Ok(after)
    }

    pub(crate) fn move_bound(&self, pr: u64, made: Time) -> Option<(Time, u64)> {
        self.seen
            .get(&pr)
            .filter(|s| s.made == made && s.timed)
            .and_then(|s| Some((s.moved?, s.floor)))
    }

    pub(crate) fn timed_visit(&self, pr: u64, made: Time) -> Option<&str> {
        self.seen
            .get(&pr)
            .filter(|s| s.made == made && s.timed)
            .map(|s| s.visit.as_str())
    }

    /// The EVT place after which evidence counts for `pr`'s noted visit, if `made` matches.
    pub fn after(&self, pr: u64, made: Time) -> Option<u64> {
        self.seen
            .get(&pr)
            .filter(|s| s.made == made)
            .map(|s| s.after)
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
    // Keep a contiguous suffix for each PR. Under pressure shorten all
    // suffixes together, down to just the mandatory visit records. Carry
    // needs a retained source and destination, so truncation fails closed.
    fn document(&self, seen: &mut BTreeMap<u64, Seen>, limit: usize) -> Value {
        let mut keep = MAX_TRAIL;
        loop {
            for row in seen.values_mut() {
                let excess = row.trail.len().saturating_sub(keep);
                row.trail.drain(..excess);
            }
            let mut value = json!({"seen": seen});
            if !self.refused.is_empty() {
                value["refused"] = json!(self.refused);
            }
            if let Some(at) = self.unsure {
                value["unsure"] = json!(at);
            }
            if keep == 0 || value.to_string().len() <= limit {
                return value;
            }
            keep /= 2;
        }
    }

    async fn save(&mut self, mut seen: BTreeMap<u64, Seen>) -> Result<(), HubError> {
        let value = self.document(&mut seen, hgl_ai_kit::hub::nats::MAX_DOC_BYTES);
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
    /// The newest edit that can have moved its base: the receiver answers only about one
    /// that is open onto `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<u64>,
    /// The newest place that named its task, and the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<(u64, u64)>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static PULL_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Pull {
    pub fn of(m: &Message) -> Option<(Name, Self)> {
        #[cfg(test)]
        PULL_CALLS.set(PULL_CALLS.get() + 1);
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
        let edited = m.body["kind"] == "pull-request-edited" && m.body["base_changed"] != false;
        let pull = Self {
            head,
            read,
            base: edited.then_some(seq),
            task: a.issue.map(|task| (seq, task)),
        };
        Some((name, pull))
    }

    pub fn add(&mut self, other: &Self) {
        self.head = self.head.max(other.head);
        self.read = self.read.into_iter().chain(other.read).min();
        self.base = self.base.max(other.base);
        self.task = self.task.max(other.task);
    }

    /// Ordered evidence within one visit. A supplement does not start a
    /// new visit. Two different task numbers invalidate the whole proof.
    pub(crate) fn supplement(&mut self, other: &Self) -> bool {
        if matches!((self.task(), other.task()), (Some(a), Some(b)) if a != b) {
            return false;
        }
        if self.head.is_none() && self.read.is_none() {
            self.head = other.head;
            self.read = other.read;
        }
        self.task = self.task.max(other.task);
        true
    }

    /// The task that was named last.
    pub fn task(&self) -> Option<u64> {
        self.task.map(|(_, task)| task)
    }

    /// A head read alone does not bind a task, and a binding from before
    /// the most recent opening or push belongs to an earlier visit.
    pub(crate) fn visit_task(&self) -> Option<u64> {
        let (at, task) = self.task?;
        let start = match self.head {
            Some((_, false)) => return None,
            Some((seq, true)) => seq,
            None => self.read?,
        };
        (at >= start && task > 0).then_some(task)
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
