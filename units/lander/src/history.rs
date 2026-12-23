//! The lander's own copy of the EVT facts it judges by, at their original
//! places. EVT ages out (14 days in the kit's layout) and a landing needs
//! every place from the first, so each delivery is saved here before it is
//! acknowledged. A place never delivered stays missing. Only a change that is
//! proved to have begun after it can land (`loss.rs`).
use crate::{
    evidence::Target,
    loss::{self, Lost, Turns},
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
/// The head of a copy whose EVT is gone, by the time when that was made.
const KEPT: &str = "doc.lander.evidence.before.";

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

/// The kinds that a landing rests on, each a subject of EVT.
pub(crate) fn kinds() -> impl Iterator<Item = &'static str> {
    FACTS.into_iter().chain([NOT_RUN])
}

pub fn is_fact(m: &Message) -> bool {
    FACTS.contains(&m.env.kind.as_str()) || m.env.kind == NOT_RUN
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

/// When the hub made the stream of the bridge's documents.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Seats {
    made: Time,
    /// The EVT tail, read after that time. It says nothing of a loss that
    /// begins earlier: the bridge's stream can have been another one then.
    after: u64,
}

/// The copy that this one follows, of an EVT that is gone.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Before {
    made: Time,
    through: u64,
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
    /// Once saved it is never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seats: Option<Seats>,
    /// All that this one's EVT held is lost to this copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<Before>,
}

impl Head {
    fn new(made: Time) -> Self {
        Self {
            made,
            through: 0,
            missing: Vec::new(),
            pages: Vec::new(),
            facts: 0,
            seats: None,
            before: None,
        }
    }

    fn read(value: Value) -> Result<Self> {
        serde_json::from_value(value).context("invalid evidence head")
    }

    /// One that follows another has what was saved before the loss.
    fn lacks_seats(&self) -> bool {
        self.seats.is_none() && self.before.is_none()
    }

    /// When the bridge's stream was made, if that was saved before every loss.
    fn seats(&self) -> Option<Time> {
        let seats = self.seats?;
        let later = self.missing.iter().all(|(a, _)| *a > seats.after);
        later.then_some(seats.made)
    }

    /// The first head of a copy of the EVT made at `made`, which follows this
    /// one. No place of this one is in it.
    fn follow(&self, made: Time) -> Self {
        // What came after `through` is lost too.
        let read = self.seats.is_some_and(|s| self.through >= s.after);
        let seats = self.seats().filter(|_| read);
        Self {
            seats: seats.map(|made| Seats { made, after: 0 }),
            before: Some(Before {
                made: self.made,
                through: self.through,
            }),
            ..Self::new(made)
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
             nothing lands before the lander has started again"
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

/// `None`: it cannot be read now. Until it is saved, no loss is got past.
pub(crate) async fn seats(hub: &dyn Hub, made: Time) -> Option<Seats> {
    let read = async {
        let seats = hub.stream_state(loss::SEATS).await?;
        // Read second: what comes after it was published beside that stream.
        let evt = hub.stream_state("evt.>").await?;
        Ok::<_, HubError>((evt.created == made).then_some(Seats {
            made: seats.created,
            after: evt.last,
        }))
    };
    read.await.unwrap_or_else(|e| {
        let why = crate::redact::redact(&e.to_string());
        tracing::warn!(%why, "the time of the seat documents is not saved");
        None
    })
}

/// Keep the head of a copy that ends, whole. An earlier start can have stopped
/// after this write.
async fn keep(hub: &dyn Hub, made: Time, head: Value) -> Result<()> {
    let name = format!("{KEPT}{}", made.format("%Y%m%dT%H%M%S%9fZ"));
    match hub.doc_create(&name, head.clone()).await {
        Err(HubError::Conflict { .. }) => {
            let kept = hub.doc_get(&name).await?.context("lost kept head")?;
            if kept.value != head {
                hub.doc_update(&name, head, kept.revision).await?;
            }
        }
        created => _ = created?,
    }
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
    /// [Self::load] at the start of the lander. It begins the copy, also where
    /// EVT was made again: the old one is kept beside it, and none of its
    /// facts and places is in the new one.
    pub async fn open(hub: Arc<dyn Hub>) -> Result<Self> {
        let written = match hub.doc_get(HEAD).await? {
            None => {
                let made = evt_made(hub.as_ref()).await?;
                let mut head = Head::new(made);
                head.seats = seats(hub.as_ref(), made).await;
                hub.doc_create(HEAD, json!(head)).await
            }
            Some(saved) => {
                let old = Head::read(saved.value.clone())?;
                let next = match evt_made(hub.as_ref()).await {
                    Ok(made) if made != old.made => {
                        keep(hub.as_ref(), old.made, saved.value).await?;
                        Some(old.follow(made))
                    }
                    Ok(made) if old.lacks_seats() => {
                        let seats = seats(hub.as_ref(), made).await;
                        seats.map(|s| Head {
                            seats: Some(s),
                            ..old
                        })
                    }
                    // A push made before can still be settled without it.
                    Ok(_) | Err(_) => None,
                };
                match next {
                    Some(head) => hub.doc_update(HEAD, json!(head), saved.revision).await,
                    None => Ok(saved.revision),
                }
            }
        };
        match written {
            // Another instance was first.
            Ok(_) | Err(HubError::Conflict { .. }) => Self::load(hub).await,
            Err(e) => Err(e.into()),
        }
    }

    /// A page is written before the head that counts it. A row the head does
    /// not count yet is delivered again. A counted one that is gone is an
    /// error: its place would read as passed.
    pub async fn load(hub: Arc<dyn Hub>) -> Result<Self> {
        let saved = hub.doc_get(HEAD).await?.context("lost evidence head")?;
        let head = Head::read(saved.value)?;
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

    /// What of EVT this copy will never have, unless it is delivered yet.
    pub(crate) fn lost(&self) -> Option<Lost> {
        let head = &self.head;
        (head.before.is_some() || !head.missing.is_empty()).then(|| Lost {
            ranges: head.missing.iter().map(|&(a, b)| a..=b).collect(),
            remade: head.before.map(|_| head.made),
            seats: head.seats(),
        })
    }

    /// The EVT for which [seats] is still to be read and saved.
    pub(crate) fn lacks_seats(&self) -> Option<Time> {
        self.head.lacks_seats().then_some(self.head.made)
    }

    pub(crate) async fn save_seats(&mut self, seats: Seats) -> Result<()> {
        // Another instance can have saved it, and this one read that since.
        if !self.head.lacks_seats() {
            return Ok(());
        }
        let head = Head {
            seats: Some(seats),
            ..self.head.clone()
        };
        self.save_head(head).await
    }

    /// The kit keeps a message set aside with its place, also when EVT is made
    /// again. There that place is another event's (`unskip`).
    async fn of_this_evt(&self, m: &Message) -> Result<()> {
        let made = self.head.made;
        if m.accepted_at().is_some_and(|at| at > made) {
            return Ok(());
        }
        // An older kit kept no time. What the hub has at the place decides.
        let there = self.hub.read_at(&m.place).await?;
        ensure!(
            there.is_some_and(|there| there == *m),
            "{} is not shown to be of the EVT made at {made:?}: its place {} counts for nothing",
            m.env.id,
            m.place.seq
        );
        Ok(())
    }

    /// Save one delivery at its place. `true`: a new fact. A copy delivered
    /// again changes nothing. A revision another instance wrote is a
    /// [HubError::Conflict]: load again, then take the message again.
    pub async fn take(&mut self, m: &Message, page_bytes: usize) -> Result<bool> {
        ensure!(
            m.place.stream == hub::EVENTS && m.place.seq > 0,
            "not an EVT delivery"
        );
        self.of_this_evt(m).await?;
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
            unproved: self.lost().map(|lost| format!("{lost} is lost")),
        }
    }

    /// [Self::view] past what is lost, where nothing lost can be about the
    /// change. `read`: the turns of its task, read before this, and for what loss.
    pub(crate) fn view_past(
        &self,
        t: Target<'_>,
        issues: Issues,
        read: Option<&(Lost, Turns)>,
    ) -> View {
        let mut view = self.view(t, issues);
        let Some(lost) = self.lost() else {
            return view;
        };
        view.unproved = match read {
            Some((of, turns)) if *of == lost => loss::unproved(&lost, turns, &view.events),
            _ => Some(format!("{lost} was lost just now: the next look judges it")),
        };
        if view.unproved.is_none() {
            view.passed.extend(lost.ranges);
        }
        view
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
/// is in neither, so the judge refuses the history as incomplete, except where
/// [History::view_past] proves that it holds nothing about the change.
pub struct View {
    repo: String,
    issue: u64,
    pr: u64,
    pub issues: Issues,
    pub events: Vec<Message>,
    pub passed: Vec<RangeInclusive<u64>>,
    pub through: u64,
    /// Why something that is lost can be about the change: nothing lands then.
    pub unproved: Option<String>,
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
