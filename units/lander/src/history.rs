//! The lander's own copy of the EVT facts it judges by, at their original
//! places. EVT ages out (14 days in the kit's layout) and a landing needs
//! every place from the first, so each delivery is saved here before it is
//! acknowledged. A place never delivered stays missing and blocks a landing.
use crate::{
    evidence::Target,
    risk::{Issues, short},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, HubError, Message, Place, Revision, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::Arc;

const HEAD: &str = "doc.lander.evidence";
const PAGES: &str = "doc.lander.evidence.page.";

/// The events a landing can rest on (`consumes` of unit.toml). Every other
/// kind is only counted.
const FACTS: [&str; 11] = [
    "evt.roles.ready",
    "evt.roles.receipt",
    "evt.roles.signoff",
    "evt.bridge.turn",
    "evt.forge.comment",
    "evt.forge.issue",
    "evt.forge.pr",
    "evt.forge.review",
    "evt.builder.built",
    "evt.builder.not_run",
    "evt.tester.verdict",
];
const NOT_RUN: &str = "evt.tester.not_run";
/// The designer's word on a contract, and the request for it. Only a change of
/// the contracts rests on them.
const READS: [&str; 3] = ["evt.roles.done", "evt.roles.blocked", DECISION];
const DECISION: &str = "evt.coordinator.decision";
/// The rule of the one decision that is a fact. The others follow what the
/// lander says, and would wake it for nothing.
pub(crate) const READ_RULE: &str = "contract-read";

/// The kinds that a landing rests on, each a subject of EVT. `contracts`: it
/// changes them.
pub(crate) fn kinds(contracts: bool) -> impl Iterator<Item = &'static str> {
    let reads = READS.into_iter().filter(move |_| contracts);
    FACTS.into_iter().chain([NOT_RUN]).chain(reads)
}

pub fn is_fact(m: &Message) -> bool {
    let kind = m.env.kind.as_str();
    if kind == DECISION {
        return m.body["rule"] == READ_RULE;
    }
    FACTS.contains(&kind) || kind == NOT_RUN || READS.contains(&kind)
}

/// Whether a fact can bear on this change. One that names other work only
/// cannot. One that names none, or no repository, always can.
pub fn concerns(m: &Message, repo: &str, issue: u64, pr: u64) -> bool {
    if !is_fact(m) {
        return false;
    }
    let b = &m.body;
    let mut named = Vec::new();
    let mut name = |repo: Option<&str>, n: Option<u64>| {
        if let Some(n) = n {
            named.push((repo.map(str::to_owned), n));
        }
    };
    let about = m.env.about.as_ref();
    let home = about.and_then(|a| a.repo.as_deref()).or(b["repo"].as_str());
    if let Some(a) = about {
        name(home, a.issue);
        name(home, a.pr);
    }
    for key in ["number", "pr", "issue"] {
        name(home, b[key].as_u64());
    }
    for key in ["task", "seat"] {
        name(b[key]["repo"].as_str().or(home), b[key]["issue"].as_u64());
    }
    if let Some(hub::Seat::Worker { repo, issue, .. } | hub::Seat::Topic { repo, issue, .. }) =
        m.env.from_seat()
    {
        name(Some(&repo), Some(issue));
    }
    if named.is_empty() {
        return home.is_none_or(|r| r == repo);
    }
    named
        .iter()
        .any(|(r, n)| r.as_deref().is_none_or(|r| r == repo) && (*n == issue || *n == pr))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Head {
    /// When the hub made the EVT that every place here is of. It is asked
    /// for and saved before the first event is taken, and never changed.
    made: Time,
    /// Every place up to here was delivered or is in `missing`.
    through: u64,
    /// Places passed without a delivery, as inclusive ranges.
    missing: Vec<(u64, u64)>,
    /// Every page, by its own id. The last one takes the next fact. A page
    /// that no head names was written by a reader that lost.
    pages: Vec<String>,
    /// How many facts the pages hold together. Fewer read back is a loss.
    facts: u64,
}

impl Head {
    fn new(made: Time) -> Self {
        Self {
            made,
            through: 0,
            missing: Vec::new(),
            pages: Vec::new(),
            facts: 0,
        }
    }

    fn fill(&mut self, seq: u64) {
        self.missing = std::mem::take(&mut self.missing)
            .into_iter()
            .flat_map(|(a, b)| {
                if !(a..=b).contains(&seq) {
                    return vec![(a, b)];
                }
                let left = (a < seq).then(|| (a, seq - 1));
                let right = (seq < b).then(|| (seq + 1, b));
                left.into_iter().chain(right).collect()
            })
            .collect();
    }

    fn lacks(&self, seq: u64) -> bool {
        seq > self.through || self.missing.iter().any(|(a, b)| (*a..=*b).contains(&seq))
    }
}

/// EVT was deleted and made again since the copy was begun. Its places start
/// again, so the copy says nothing about them.
#[derive(Debug)]
pub struct Remade {
    saved: Time,
    now: Time,
}

impl std::fmt::Display for Remade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { saved, now } = self;
        write!(
            f,
            "EVT was made again at {now:?}, the evidence is of the one made at {saved:?}: \
             nothing lands"
        )
    }
}

impl std::error::Error for Remade {}

async fn evt_made(hub: &dyn Hub) -> Result<Time, HubError> {
    Ok(hub.stream_state("evt.>").await?.created)
}

/// Whether EVT is still the one made at `saved`: a [Remade] if it is not.
pub async fn same_evt(hub: &dyn Hub, saved: Time) -> Result<()> {
    let now = evt_made(hub).await?;
    ensure!(now == saved, Remade { saved, now });
    Ok(())
}

pub struct History {
    hub: Arc<dyn Hub>,
    head: Head,
    head_revision: Revision,
    page_revision: Option<Revision>,
    page: Vec<Value>,
    facts: BTreeMap<u64, Message>,
}

fn row(m: &Message) -> Value {
    json!({"seq": m.place.seq, "message": m.to_json()})
}

impl History {
    /// A page is written before the head that counts it. A row the head does
    /// not count yet is delivered again. A counted one that is gone is an
    /// error: its place would read as passed.
    pub async fn load(hub: Arc<dyn Hub>) -> Result<Self> {
        let saved = match hub.doc_get(HEAD).await? {
            None => {
                let head = json!(Head::new(evt_made(hub.as_ref()).await?));
                match hub.doc_create(HEAD, head).await {
                    // Another instance was first.
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
                hub.doc_get(HEAD).await?
            }
            saved => saved,
        };
        let saved = saved.context("lost evidence head")?;
        let head: Head = serde_json::from_value(saved.value).context("invalid evidence head")?;
        let head_revision = saved.revision;
        let mut history = Self {
            hub: hub.clone(),
            head,
            head_revision,
            page_revision: None,
            page: Vec::new(),
            facts: BTreeMap::new(),
        };
        for id in &history.head.pages {
            let doc = hub.doc_get(&format!("{PAGES}{id}")).await?;
            let doc = doc.with_context(|| format!("lost evidence page {id}"))?;
            let rows = doc.value["facts"]
                .as_array()
                .context("invalid evidence page")?
                .clone();
            for row in &rows {
                let seq = row["seq"].as_u64().context("invalid evidence place")?;
                if history.head.lacks(seq) {
                    continue;
                }
                let bytes = serde_json::to_vec(&row["message"])?;
                let m = Message::decode(&bytes, Place::new(hub::EVENTS, seq))
                    .map_err(|_| anyhow::anyhow!("invalid evidence at EVT {seq}"))?;
                ensure!(
                    history.facts.insert(seq, m.clone()).is_none_or(|o| o == m),
                    "conflicting evidence at EVT {seq}"
                );
            }
            history.page_revision = Some(doc.revision);
            history.page = rows;
        }
        ensure!(
            history.facts.len() as u64 == history.head.facts,
            "lost evidence: {} of {} facts",
            history.facts.len(),
            history.head.facts
        );
        Ok(history)
    }

    pub fn through(&self) -> u64 {
        self.head.through
    }

    /// Every fact, in the order of its place.
    pub fn facts(&self) -> impl Iterator<Item = &Message> {
        self.facts.values()
    }

    pub fn missing(&self) -> &[(u64, u64)] {
        &self.head.missing
    }

    /// Save one delivery at its place. `true`: a new fact. A copy delivered
    /// again changes nothing. A revision another instance wrote is a
    /// [HubError::Conflict]: load again, then take the message again.
    pub async fn take(&mut self, m: &Message, page_bytes: usize) -> Result<bool> {
        ensure!(
            m.place.stream == hub::EVENTS && m.place.seq > 0,
            "not an EVT delivery"
        );
        let seq = m.place.seq;
        if !self.head.lacks(seq) {
            return Ok(false);
        }
        let mut head = self.head.clone();
        if seq > head.through {
            if seq > head.through + 1 {
                head.missing.push((head.through + 1, seq - 1));
            }
            head.through = seq;
        } else {
            head.fill(seq);
        }
        let fact = is_fact(m);
        if fact {
            let mut rows = self.page.clone();
            // One written before an interruption that lost the head.
            rows.retain(|r| r["seq"] != seq);
            rows.push(row(m));
            let mut value = json!({"facts": rows});
            let fits = rows.len() == 1 || serde_json::to_vec(&value)?.len() <= page_bytes;
            let mut revision = self.page_revision;
            if head.pages.is_empty() || !fits {
                // Under a new id, so that two readers never write one page
                // from different heads. The head decides whose counts.
                head.pages.push(hub::new_id());
                rows = vec![row(m)];
                value = json!({"facts": rows});
                revision = None;
            }
            head.facts += 1;
            let id = head.pages.last().expect("page");
            let name = format!("{PAGES}{id}");
            let written = write(self.hub.as_ref(), &name, value, revision).await?;
            self.save_head(head).await?;
            self.page_revision = Some(written);
            self.page = rows;
            self.facts.insert(seq, m.clone());
            return Ok(true);
        }
        self.save_head(head).await?;
        Ok(false)
    }

    /// When the EVT that this is a copy of was made.
    pub fn made(&self) -> Time {
        self.head.made
    }

    async fn save_head(&mut self, head: Head) -> Result<()> {
        let value = serde_json::to_value(&head)?;
        let at = Some(self.head_revision);
        self.head_revision = write(self.hub.as_ref(), HEAD, value, at).await?;
        self.head = head;
        Ok(())
    }

    /// The task that Forge last named for this pull request.
    pub fn task_of(&self, repo: &str, pr: u64) -> Option<u64> {
        self.facts.values().rev().find_map(|m| {
            let a = m.env.about.as_ref()?;
            (m.env.sender == "forge"
                && m.env.kind == "evt.forge.pr"
                && a.repo.as_deref() == Some(repo)
                && a.pr == Some(pr))
            .then_some(a.issue)?
        })
    }

    /// `issues`: what the forge's risk evidence names beside the task. Their
    /// own events count too, in any repository.
    pub fn view(&self, t: Target<'_>, issues: Issues) -> View {
        let events: Vec<_> = self
            .facts
            .values()
            .filter(|m| concerns(m, t.repo, t.issue, t.pr) || names_one(m, &issues))
            .cloned()
            .collect();
        let mut passed = Vec::new();
        let mut next = 1;
        let kept = events.iter().map(|m| (m.place.seq, m.place.seq));
        let mut stops: Vec<_> = kept.chain(self.head.missing.iter().copied()).collect();
        stops.sort_unstable();
        for (a, b) in stops {
            if next < a {
                passed.push(next..=a - 1);
            }
            next = b + 1;
        }
        if next <= self.head.through {
            passed.push(next..=self.head.through);
        }
        View {
            repo: t.repo.into(),
            issue: t.issue,
            pr: t.pr,
            issues,
            events,
            passed,
            through: self.head.through,
        }
    }
}

async fn write(
    hub: &dyn Hub,
    name: &str,
    value: Value,
    revision: Option<Revision>,
) -> Result<Revision, HubError> {
    match revision {
        Some(r) => hub.doc_update(name, value, r).await,
        None => hub.doc_create(name, value).await,
    }
}

/// One change's facts and every other place read and passed. A missing place
/// is in neither, so the judge refuses the history as incomplete.
pub struct View {
    repo: String,
    issue: u64,
    pr: u64,
    pub issues: Issues,
    pub events: Vec<Message>,
    pub passed: Vec<RangeInclusive<u64>>,
    pub through: u64,
}

fn names_one(m: &Message, issues: &Issues) -> bool {
    let repo = m.env.about.as_ref().and_then(|a| a.repo.as_deref());
    m.env.kind == "evt.forge.issue"
        && repo
            .zip(m.body["number"].as_u64())
            .is_some_and(|(repo, n)| issues.contains(&(short(repo), n)))
}

impl View {
    pub fn concerns(&self, m: &Message) -> bool {
        concerns(m, &self.repo, self.issue, self.pr) || names_one(m, &self.issues)
    }

    /// Read each place up to `place`, in order, without a consumer. `true`: a
    /// fact about this change arrived. `Err`: a place holds nothing readable.
    pub async fn extend(&mut self, hub: &dyn Hub, place: u64) -> Result<bool> {
        let mut news = false;
        while self.through < place {
            let seq = self.through + 1;
            let m = hub
                .read_at(&Place::new(hub::EVENTS, seq))
                .await?
                .with_context(|| format!("unreadable EVT {seq}"))?;
            if self.concerns(&m) {
                news = true;
                self.events.push(m);
            } else {
                self.passed.push(seq..=seq);
            }
            self.through = seq;
        }
        Ok(news)
    }
}

#[cfg(test)]
mod tests;
