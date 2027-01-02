//! The lander's own copy of the EVT facts it judges by, at their original
//! places. EVT ages out (14 days in the kit's layout) and a landing needs
//! every place from the first, so each delivery is saved here before it is
//! acknowledged. A place never delivered stays missing. Only a change that is
//! proved to have begun after it can land (`loss.rs`).
//!
//! No fact is ever dropped: a writer link or a label can count for a later
//! pull request of the same task. A full page is only put away: the [Index]
//! says where the facts of a subject are, and only those pages are read again.
use crate::{
    evidence::Target,
    loss::{self, Lost, Turns},
    queue::NotNow,
    risk::{Issues, short},
    settings::Figures,
    unread,
    visits::{Name, Pull},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{EventStep, Hub, HubError, Message, Place, Revision, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::sync::Arc;
mod published;
pub(crate) use published::Published;

mod decisions;
mod index;
mod mend;
use index::{Changes, Index, Lately, Nodes, Ref};

/// Every document of the lander.
const OWN: &str = "doc.lander.";
const HEAD: &str = "doc.lander.evidence";
const PAGES: &str = "doc.lander.evidence.page.";
/// The head of a copy whose EVT is gone, by the time when that was made.
const ENDED: &str = "doc.lander.evidence.before.";

/// The kinds of keys in the index: a fact under a subject, what Forge told of
/// a pull request, and each pull request that is open by that.
const FACT: &str = "fact!";
const PULL: &str = "pull!";
const OPEN: &str = "open!";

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
/// The designer's word on a change, and the requests for it and for the
/// reviews. Only a change that needs the designer's read rests on them all.
const READS: [&str; 3] = ["evt.roles.done", OBJECTION, DECISION];
/// The word of a designer or an architect against a change.
const OBJECTION: &str = "evt.roles.blocked";
const DECISION: &str = "evt.coordinator.decision";
/// The rule of the request for the designer's read. That, each request for a
/// review and operator steps to land or set aside a writer line are facts. The
/// others follow what the lander says, and would wake it for nothing.
pub(crate) const READ_RULE: &str = "contract-read";

/// The kinds that a landing rests on, each a subject of EVT. `read`: it
/// needs the designer's read. `bar`: it needs the architect's sign-off, which a
/// later objection withdraws.
pub(crate) fn kinds(read: bool, bar: bool) -> impl Iterator<Item = &'static str> {
    let reads = READS.into_iter();
    let reads = reads.filter(move |kind| read || (bar && *kind == OBJECTION));
    FACTS.into_iter().chain([NOT_RUN]).chain(reads)
}

fn writer_decision(m: &Message) -> bool {
    m.env.kind == DECISION
        && m.body["action"] == "superseded"
        && m.body["detached_writer_head"].is_string()
}

pub fn is_fact(m: &Message) -> bool {
    let kind = m.env.kind.as_str();
    if kind == DECISION {
        let b = &m.body;
        return b["rule"] == READ_RULE
            || b["action"] == "review"
            || writer_decision(m)
            || (b["action"] == "land" && b["override"].is_object());
    }
    FACTS.contains(&kind) || kind == NOT_RUN || READS.contains(&kind)
}

/// The facts that can change a judgement without naming the change. The risk
/// document is out of date after an issue, a comment or a review of an unknown
/// number (`risk::begins`), and the work of a gate is found by its own ID
/// (`plan.rs`). Of every other kind the judge takes only what names the change.
const UNNAMED: [&str; 7] = [
    "evt.forge.comment",
    "evt.forge.issue",
    "evt.forge.review",
    "evt.builder.built",
    "evt.builder.not_run",
    "evt.tester.verdict",
    NOT_RUN,
];

/// Whether a fact can be about any change at all. A turn of a control seat
/// names none, and wakes no loop.
pub(crate) fn is_news(m: &Message) -> bool {
    is_fact(m) && (UNNAMED.contains(&m.env.kind.as_str()) || !names(m).1.is_empty())
}

/// Whether a fact can bear on this change. One that names other work only
/// cannot. One that names none, or no repository, can where its kind needs no
/// name ([UNNAMED]).
pub fn concerns(m: &Message, repo: &str, issue: u64, pr: u64) -> bool {
    if !is_news(m) {
        return false;
    }
    let (home, named) = names(m);
    if named.is_empty() {
        return home.is_none_or(|r| r == repo);
    }
    named
        .iter()
        .any(|(r, n)| r.as_deref().is_none_or(|r| r == repo) && (*n == issue || *n == pr))
}

/// The repository a fact is of, and each issue and pull request it names.
fn names(m: &Message) -> (Option<&str>, Vec<(Option<String>, u64)>) {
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
    if m.env.kind == "evt.bridge.turn" {
        let target = &b["target"];
        name(target["repo"].as_str().or(home), target["issue"].as_u64());
    }
    if let Some(hub::Seat::Worker { repo, issue, .. } | hub::Seat::Topic { repo, issue, .. }) =
        m.env.from_seat()
    {
        name(Some(&repo), Some(issue));
    }
    (home, named)
}

/// A repository in a key. An event can carry a name of any size.
fn plain(repo: &str) -> String {
    let fits = |c: u8| c.is_ascii_alphanumeric() || b"._-/".contains(&c);
    if (1..=64).contains(&repo.len()) && repo.bytes().all(fits) {
        return repo.into();
    }
    format!("~{:x}", Sha256::digest(repo))
}

/// A subject in the index, `*` where a fact names no repository or no number.
/// Names that fall together here only cost a read.
fn subject(repo: Option<&str>, n: Option<u64>) -> String {
    let repo = repo.map_or_else(|| "*".into(), |repo| plain(&short(repo)));
    match n {
        Some(n) => format!("{repo}#{n:020}"),
        None => format!("{repo}#*"),
    }
}

/// A pull request in the index, or all of a repository.
fn pull_key(kind: &str, repo: &str, pr: Option<u64>) -> String {
    let pr = pr.map_or_else(String::new, |pr| format!("{pr:020}"));
    format!("{kind}{}#{pr}", plain(repo))
}

fn number(key: &str, before: char) -> Result<u64> {
    let last = key.rsplit(before).next().and_then(|n| n.parse().ok());
    last.context("invalid evidence index")
}

#[cfg(test)]
thread_local! {
    pub(crate) static SUBJECT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Where a fact is found: under one of these for each change that it
/// [concerns], and for an issue's event under that issue.
fn subjects(m: &Message) -> Vec<String> {
    #[cfg(test)]
    SUBJECT_CALLS.set(SUBJECT_CALLS.get() + 1);
    let (home, named) = names(m);
    if named.is_empty() {
        return if UNNAMED.contains(&m.env.kind.as_str()) {
            vec![subject(home, None)]
        } else {
            vec!["archive".into()]
        };
    }
    let named = named.iter();
    named
        .map(|(r, n)| subject(r.as_deref(), Some(*n)))
        .collect()
}

/// When the hub made the stream of the bridge's documents.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Seats {
    made: Time,
    /// The EVT tail, read after that time. It says nothing of a loss that
    /// begins earlier: the bridge's stream can have been another one then.
    after: u64,
    /// A head made anew misses places up to `after` that the old one had read, and lost no
    /// fact. So nothing that such a place held can be about a change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    read: bool,
    /// That stream was there before the first event of this EVT, so its documents have
    /// every turn that EVT tells of, also those up to `after`. A copy that follows another
    /// has it always: without it, a lander from before hgl-ai#5259 took the time unproved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    older: bool,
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
    /// Older readers counted detached writer decisions as passed places.
    #[serde(default)]
    writer_decisions: bool,
    /// Non-news is kept under fact!archive! for repair only.
    #[serde(default)]
    archived: bool,
    /// The index of the facts in all earlier pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<Ref>,
    /// The pages since, by their own ids. The last one takes the next fact. A
    /// page that neither this nor the index names was written by a reader that
    /// lost.
    pages: Vec<String>,
    /// How many facts there are, and how many of them are in the index. Fewer
    /// read back from the pages since is a loss.
    facts: u64,
    #[serde(default)]
    indexed: u64,
    /// Once saved it is never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seats: Option<Seats>,
    /// All that this one's EVT held is lost to this copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<Before>,
    /// When it was made anew for one that could not be read (`mend.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rebuilt: Option<Time>,
}

impl Head {
    fn new(made: Time) -> Self {
        Self {
            made,
            through: 0,
            missing: Vec::new(),
            writer_decisions: true,
            archived: true,
            root: None,
            pages: Vec::new(),
            facts: 0,
            indexed: 0,
            seats: None,
            before: None,
            rebuilt: None,
        }
    }

    fn read(value: Value) -> Result<Self> {
        let head: Self = serde_json::from_value(value).context("invalid evidence head")?;
        ensure!(
            in_order(&head.missing, head.through),
            "invalid evidence head: its missing places are not in order up to {}",
            head.through
        );
        Ok(head)
    }

    /// One that follows another, or was made anew, has what was saved before the loss.
    fn lacks_seats(&self) -> bool {
        self.seats.is_none() && self.before.is_none() && self.rebuilt.is_none()
    }

    /// When the bridge's stream was made, if that was saved before every loss.
    fn seats(&self) -> Option<Time> {
        let seats = self.seats.filter(|s| s.older || self.before.is_none())?;
        let later = self.missing.iter().all(|(a, _)| *a > seats.after);
        (later || seats.read).then_some(seats.made)
    }

    /// The first head of a copy of the EVT made at `made`, which follows this
    /// one. No place of this one is in it.
    fn follow(&self, made: Time) -> Self {
        // What came after `through` is lost too. So are the facts up to `after`: a turn from
        // before the bridge's stream was made is then in no document (hgl-ai#5259).
        let covers = self.seats.is_some_and(|s| {
            self.through >= s.after && (s.after == 0 || s.older || s.made < self.made)
        });
        let seats = self.seats().filter(|_| covers);
        Self {
            seats: seats.map(|made| Seats {
                made,
                after: 0,
                read: false,
                older: true,
            }),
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

/// Whether these ranges are in order, each after the one before and none past `through`.
fn in_order(ranges: &[(u64, u64)], through: u64) -> bool {
    let mut last = 0;
    ranges.iter().all(|&(a, b)| {
        let after = last < a && a <= b && b <= through;
        last = b;
        after
    })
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

/// The facts of the copy that name this pull request, then each `evt.forge.pr` after them
/// up to the EVT tail. The copy can be behind. A [Remade] if EVT is not, or no longer, the one
/// of the copy, whatever else fails: a caller can go on without evidence that cannot be read.
pub(crate) async fn pulls_now(
    hub: &dyn Hub,
    history: &Published,
    repo: &str,
    pr: u64,
) -> Result<Vec<Message>> {
    let made = history.read().made();
    let read = pulls_read(hub, history, repo, pr, None).await;
    // Asked last: then all that was read is of that EVT.
    let other = NotNow("the evidence is not known to be of this EVT");
    same_evt(hub, made).await.context(other)?;
    read
}

/// Mark-only recovery cannot fill a missing task binding from today's
/// queue. Require a complete read through the saved pre-push cutoff.
pub(crate) async fn train_pulls(
    hub: &dyn Hub,
    history: &Published,
    repo: &str,
    pr: u64,
    bound: &crate::attempt::Bound,
) -> Result<Vec<Message>> {
    let facts = pulls_read(hub, history, repo, pr, Some(bound)).await?;
    same_evt(hub, bound.created).await?;
    Ok(facts)
}

async fn pulls_read(
    hub: &dyn Hub,
    history: &Published,
    repo: &str,
    pr: u64,
    bound: Option<&crate::attempt::Bound>,
) -> Result<Vec<Message>> {
    let (mut facts, through) = {
        let mut history = history.read();
        if let Some(bound) = bound {
            ensure!(
                history.made() == bound.created
                    && history
                        .missing()
                        .iter()
                        .all(|(first, _)| *first > bound.after),
                "incomplete task history for train member #{pr}"
            );
        }
        let facts = history.of_pull(repo, pr).await;
        let facts = facts.context(NotNow("the lander cannot read its evidence"))?;
        (facts, history.through())
    };
    let mut tail = hub.events_tail().await?;
    if let Some(bound) = bound {
        ensure!(bound.after <= tail.seq, "missing train event bound");
        tail.seq = bound.after;
        facts.retain(|m| m.place.seq <= tail.seq);
    }
    let pulls = ["evt.forge.pr".to_owned()];
    let mut at = Place::new(hub::EVENTS, through);
    while at.seq < tail.seq {
        let step = hub.event_next(&pulls, &at, &tail).await?;
        if bound.is_some() {
            ensure!(
                matches!(step, EventStep::Event(_) | EventStep::Passed(_)),
                "incomplete task history for train member #{pr}"
            );
        }
        let Some(place) = step.place() else { break };
        at = place.clone();
        if let EventStep::Event(m) = step {
            facts.push(*m);
        }
    }
    Ok(facts)
}

/// The task that Forge names for this pull request, by [pulls_now].
pub(crate) async fn task_now(
    hub: &dyn Hub,
    history: &Published,
    repo: &str,
    pr: u64,
) -> Result<Option<u64>> {
    Ok(task_through(
        &pulls_now(hub, history, repo, pr).await?,
        repo,
        pr,
        u64::MAX,
    )
    .task())
}

/// The task as of a confirmed push. Later edits can name a different task.
pub(crate) fn task_through<M: Borrow<Message>>(
    pulls: &[M],
    repo: &str,
    pr: u64,
    through: u64,
) -> Pull {
    let mut pull = Pull::default();
    for m in pulls
        .iter()
        .map(Borrow::borrow)
        .filter(|m| m.place.seq <= through)
    {
        if let Some((name, new)) = Pull::of(m)
            && name == (repo.to_owned(), pr)
        {
            pull.add(&new);
        }
    }
    pull
}

/// [seats] from these states of the bridge's stream and of EVT. `None`: EVT is not, or no
/// longer, the one made at `made`.
async fn seats_of(
    hub: &dyn Hub,
    made: Time,
    seats: &hub::StreamState,
    evt: &hub::StreamState,
) -> Result<Option<Seats>, HubError> {
    let (all, tail) = (["evt.>".to_owned()], Place::new(hub::EVENTS, evt.last));
    let start = Place::new(hub::EVENTS, 0);
    // Where the first event is gone, nothing shows when it came.
    let first = match hub.event_next(&all, &start, &tail).await? {
        EventStep::Event(m) => m.accepted_at(),
        _ => None,
    };
    // Asked last: the event is then of the EVT that `evt` tells of.
    let same = evt.created == made && evt_made(hub).await? == made;
    Ok(same.then_some(Seats {
        made: seats.created,
        after: evt.last,
        read: false,
        // Equal times show no order.
        older: first.is_some_and(|at| at > seats.created),
    }))
}

/// `None`: it cannot be read now. Until it is saved, no loss is got past.
pub(crate) async fn seats(hub: &dyn Hub, made: Time) -> Option<Seats> {
    let read = async {
        let seats = hub.stream_state(loss::SEATS).await?;
        // Read second: what comes after it was published beside that stream.
        let evt = hub.stream_state("evt.>").await?;
        seats_of(hub, made, &seats, &evt).await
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
    let name = format!("{ENDED}{}", made.format("%Y%m%dT%H%M%S%9fZ"));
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

/// Whether this lander has read EVT before, where its evidence has no head.
async fn begun(hub: &dyn Hub) -> Result<bool> {
    // A first start saves the head before anything else, so any other document came later.
    if !hub.doc_keys(OWN).await?.is_empty() {
        return Ok(true);
    }
    let (all, tail) = (["evt.>".to_owned()], hub.events_tail().await?);
    let mut at = Place::new(hub::EVENTS, 0);
    loop {
        let step = hub.event_next(&all, &at, &tail).await?;
        // The hub also knows of a place that it no longer has that it was acknowledged. The
        // later ones of a gap can have aged out unread.
        let (first, last) = match &step {
            EventStep::Gap { first, last } => (first, Some(last)),
            step => match step.place() {
                Some(place) => (place, None),
                None => return Ok(false),
            },
        };
        // The kit reads the events under the name of the unit.
        let settled = hub.settled("lander", "lander", first).await?;
        let Some(last) = last.filter(|_| !settled) else {
            return Ok(settled);
        };
        at = last.clone();
    }
}

/// The last committed evidence state. Health reads it even while a deferred
/// scan holds the history lock.
#[derive(Clone)]
pub(crate) struct EvidenceHealth {
    pub(crate) progress: (Time, u64, Option<Lost>),
    pub(crate) pending: bool,
}

/// The same keys as the persistent index, for the pages still named by the head.
#[derive(Default, Clone)]
struct RecentLookup {
    subjects: BTreeMap<String, BTreeSet<u64>>,
    pulls: BTreeMap<Name, Pull>,
}

impl RecentLookup {
    fn add(&mut self, m: &Message) {
        for key in subjects(m) {
            self.subjects.entry(key).or_default().insert(m.place.seq);
        }
        if let Some((name, pull)) = Pull::of(m) {
            self.pulls.entry(name).or_default().add(&pull);
        }
    }
}

type Page = Arc<BTreeMap<u64, Arc<Message>>>;

/// The storage time of each fact saved without one, by its place, with the [digest] of the
/// fact that was asked about: a page can have another one there later. `None`: EVT has that
/// fact no more, so it never will. Every [View] shares this, as each can have the same facts.
/// It keeps no fact, as these answers stay for all of them, also past [SHARED_BYTES].
#[derive(Default)]
struct Stored {
    known: std::sync::Mutex<BTreeMap<u64, (Digest256, Option<Time>)>>,
    /// Held from a question to its published answer, so that no two views ask the same.
    asking: tokio::sync::Mutex<()>,
}

/// How many storage times are asked for before the answers count and another view can ask.
const TIMES_AT_ONCE: usize = 64;

type Digest256 = [u8; 32];

/// Of the envelope and the body, and not of the place.
fn digest(m: &Message) -> Digest256 {
    let mut sum = Sha256::new();
    serde_json::to_writer(&mut sum, &(&m.env, &m.body)).expect("a message is JSON");
    sum.finalize().into()
}

impl Stored {
    /// Give these facts the times that are known. The others are returned.
    fn fill<'a>(
        &self,
        facts: impl Iterator<Item = &'a mut Arc<Message>>,
    ) -> Vec<&'a mut Arc<Message>> {
        let known = self.known.lock().expect("storage times");
        let mut unknown = Vec::new();
        for m in facts {
            match known.get(&m.place.seq).filter(|(of, _)| *of == digest(m)) {
                Some((_, Some(at))) => {
                    let m = Arc::make_mut(m);
                    m.place = m.place.clone().with_accepted_at(*at);
                }
                Some((_, None)) => {}
                None => unknown.push(m),
            }
        }
        unknown
    }
}

/// The most of one subject that stays in [Snapshot::shared], as JSON text. In memory a fact
/// takes about eight times its text, so this is about 70 MiB.
const SHARED_BYTES: usize = 8 << 20;

/// The newest of these facts that fit in `most` bytes, and whether that is all of them.
fn newest(facts: &[Arc<Message>], most: usize) -> (BTreeMap<u64, Arc<Message>>, bool) {
    let all: BTreeMap<_, _> = facts.iter().map(|m| (m.place.seq, m.clone())).collect();
    let (mut kept, mut size) = (BTreeMap::new(), 0);
    for (seq, m) in all.iter().rev() {
        size += m.to_json().to_string().len();
        if size > most {
            return (kept, false);
        }
        kept.insert(*seq, m.clone());
    }
    (kept, true)
}

/// Only the indexed facts that one look at the waiting changes needs.
/// The tail stays live, and a new index root invalidates the whole selection.
#[derive(Default)]
pub(crate) struct Selection {
    root: Option<Ref>,
    subjects: BTreeMap<String, Vec<Arc<Message>>>,
}

fn wanted(repo: &str, issue: u64, pr: u64, issues: &Issues) -> BTreeSet<String> {
    let mut keys: BTreeSet<_> = issues
        .iter()
        .map(|(r, n)| subject(Some(r), Some(*n)))
        .collect();
    for r in [Some(repo), None] {
        for n in [Some(issue), Some(pr), None] {
            keys.insert(subject(r, n));
        }
    }
    keys
}

pub struct History {
    data: Snapshot,
    readers: published::Readers,
    health: Option<tokio::sync::watch::Sender<EvidenceHealth>>,
    figures: Figures,
    verify_index: bool,
    recovery: decisions::Recovery,
    page_size: usize,
    /// The appendable tail. A page with unpublished rows is sealed.
    page_revision: Option<Revision>,
    page: Vec<Value>,
    /// Why and how the head was made anew for this one.
    mended: Option<String>,
}

/// Unnumbered subjects can span more pages than the page cache holds.
/// A hit for a different root only supplies facts by immutable EVT sequence.
#[derive(Clone)]
struct SharedFacts {
    root: Ref,
    head_revision: Revision,
    facts: Page,
    /// Older facts beyond SHARED_BYTES must be read again.
    whole: bool,
}

type PendingPages = BTreeMap<String, std::sync::Weak<tokio::sync::OnceCell<Page>>>;

/// The read side has no append buffer or recovery state.
#[derive(Clone)]
pub struct Snapshot {
    pin: Arc<()>,
    hub: Arc<dyn Hub>,
    head: Head,
    /// Orders publications even when an index migration leaves EVT through unchanged.
    head_revision: Revision,
    index: Index,
    recent: Arc<BTreeMap<u64, (String, Arc<Message>)>>,
    lookup: Arc<RecentLookup>,
    #[cfg(test)]
    page_reads: usize,
    read: Lately<Page>,
    shared: Arc<std::sync::Mutex<BTreeMap<String, SharedFacts>>>,
    stored: Arc<Stored>,
    pending: Arc<std::sync::Mutex<PendingPages>>,
}

impl std::ops::Deref for History {
    type Target = Snapshot;
    fn deref(&self) -> &Snapshot {
        &self.data
    }
}

impl std::ops::DerefMut for History {
    fn deref_mut(&mut self) -> &mut Snapshot {
        &mut self.data
    }
}

fn row(m: &Message) -> Value {
    let mut row = json!({"seq": m.place.seq, "message": m.to_json()});
    if let Some(at) = m.accepted_at() {
        row["accepted_at"] = json!(at);
    }
    row
}

fn place(row: &Value) -> Result<u64> {
    row["seq"].as_u64().context("invalid evidence place")
}

fn fact(row: &Value) -> Result<Message> {
    decode_row(row.clone())
}

// The hub already parsed the document. Keep Message::decode's object and
// envelope checks, moving the body out of the row without a JSON round trip.
fn decode_row(mut row: Value) -> Result<Message> {
    let seq = place(&row)?;
    let mut place = Place::new(hub::EVENTS, seq);
    if let Some(at) = row.get_mut("accepted_at") {
        place = place.with_accepted_at(serde_json::from_value(at.take())?);
    }
    let invalid = || anyhow::anyhow!("invalid evidence at EVT {seq}");
    let wire = row.get_mut("message").ok_or_else(invalid)?;
    // Wire accepts any JSON body. Leave its key in place for the kit to
    // validate, including the distinction between null and a missing key.
    let body = wire.get_mut("body").map(Value::take);
    let mut message = Message::decode(&serde_json::to_vec(wire)?, place).map_err(|_| invalid())?;
    if let Some(body) = body {
        message.body = body;
    }
    Ok(message)
}

/// A page of the copy of the EVT made at `made`. A repair tells by that time whose places
/// its rows have, also where EVT was made again within one second.
fn page_of(made: Time, rows: &[Value]) -> Value {
    json!({"made": made, "facts": rows})
}

async fn rows(hub: &dyn Hub, id: &str) -> Result<(Vec<Value>, Revision)> {
    let doc = hub.doc_get(&format!("{PAGES}{id}")).await?;
    let mut doc = doc.with_context(|| format!("lost evidence page {id}"))?;
    let Some(Value::Array(rows)) = doc.value.get_mut("facts").map(Value::take) else {
        anyhow::bail!("invalid evidence page");
    };
    Ok((rows, doc.revision))
}

fn pulls<'a>(facts: impl Iterator<Item = &'a Message>) -> BTreeMap<Name, Pull> {
    let mut pulls = BTreeMap::<Name, Pull>::new();
    for (name, pull) in facts.filter_map(Pull::of) {
        pulls.entry(name).or_default().add(&pull);
    }
    pulls
}

fn fact_key(subject: &str, seq: u64) -> String {
    format!("{FACT}{subject}!{seq:020}")
}

/// The active Ready head for `(repo, pr)` from deduplicated original events, if any.
/// Returns `(issue, head)`.
pub(crate) fn ready_head(
    repo: &str,
    pr: u64,
    task: Option<u64>,
    originals: &[&Message],
) -> Option<(u64, String)> {
    let mut closed_at = 0;
    let mut pr_head: Option<&str> = None;
    let mut pr_seq = 0;
    let mut last_push = 0;
    for &m in originals {
        let Some(a) = &m.env.about else { continue };
        if m.env.sender != "forge"
            || m.env.v != 1
            || m.env.kind != "evt.forge.pr"
            || a.repo.as_deref() != Some(repo)
            || a.pr != Some(pr)
        {
            continue;
        }
        let head = a.head.as_deref().filter(|s| crate::git::full_head(s));
        match m.body["kind"].as_str() {
            Some("pull-request-closed" | "pull-request-merged") => {
                closed_at = m.place.seq;
                pr_head = None;
                pr_seq = m.place.seq;
            }
            Some("pull-request-synchronized") => {
                let push = m.body["push"].as_u64().unwrap_or(0);
                if push > 0 && push < last_push {
                    continue;
                }
                if push > last_push {
                    last_push = push;
                }
                if let Some(h) = head {
                    pr_head = Some(h);
                    pr_seq = m.place.seq;
                }
            }
            Some("pull-request-opened" | "pull-request-read") => {
                if let Some(h) = head
                    && pr_head != Some(h)
                {
                    pr_head = Some(h);
                    pr_seq = m.place.seq;
                }
            }
            _ => {}
        }
    }
    let mut best: Option<(u64, u64, &str, bool)> = None;
    for &m in originals {
        if m.place.seq <= closed_at || m.env.kind != "evt.roles.ready" {
            continue;
        }
        let Some(a) = &m.env.about else { continue };
        let Some(head) = a.head.as_deref().filter(|s| crate::git::full_head(s)) else {
            continue;
        };
        let Some(ready_issue) = a.issue.filter(|&i| i > 0) else {
            continue;
        };
        let named_pr = a.pr == Some(pr);
        let issue = match task {
            Some(t) if t != ready_issue => continue,
            Some(t) => t,
            None if named_pr => ready_issue,
            None => continue,
        };
        if !named_pr && pr_head != Some(head) {
            continue;
        }
        let target = Target {
            repo,
            issue,
            pr,
            head,
            main: "",
        };
        if !crate::evidence::ready(m, target) {
            continue;
        }
        best = Some((m.place.seq, issue, head, named_pr));
    }
    let (ready_seq, issue, head, named_pr) = best?;
    match pr_head {
        Some(current) if current == head => {
            if crate::visits::came_back(originals.iter().copied(), (repo, pr, head), ready_seq) {
                return None;
            }
            Some((issue, head.to_owned()))
        }
        Some(_) => (named_pr && ready_seq > pr_seq).then(|| (issue, head.to_owned())),
        None => (closed_at == 0 && named_pr).then(|| (issue, head.to_owned())),
    }
}

/// The rows of the index for these facts, each with its page.
fn fact_rows<'a>(facts: impl Iterator<Item = (&'a str, &'a Message)>) -> Changes {
    let mut changes = Changes::new();
    for (page, m) in facts {
        for subject in subjects(m) {
            let key = fact_key(&subject, m.place.seq);
            changes.insert(key, Some(json!(page)));
        }
    }
    changes
}

/// The rows of the index for all that Forge told of this pull request.
fn pull_rows(changes: &mut Changes, (repo, pr): &Name, pull: &Pull) {
    let open = matches!(pull.told(), Some(Some(_)));
    let key = pull_key(OPEN, repo, Some(*pr));
    changes.insert(key, open.then_some(Value::Bool(true)));
    changes.insert(pull_key(PULL, repo, Some(*pr)), Some(json!(pull)));
}

impl History {
    fn snapshot(&self) -> EvidenceHealth {
        EvidenceHealth {
            progress: (self.made(), self.through(), self.lost()),
            pending: self.recovery_pending(),
        }
    }

    pub(crate) fn observe(&mut self) -> tokio::sync::watch::Receiver<EvidenceHealth> {
        let (send, receive) = tokio::sync::watch::channel(self.snapshot());
        self.health = Some(send);
        receive
    }

    fn report_health(&self) {
        if let Some(health) = &self.health {
            health.send_replace(self.snapshot());
        }
    }

    /// Apply live figure updates for inline head pages, index fanout and caches.
    pub fn configure(&mut self, figures: &Figures) {
        self.figures.clone_from(figures);
        self.index
            .configure(figures.evidence_index_rows, figures.evidence_index_cache);
        self.read.resize(figures.evidence_page_cache);
    }

    /// [Self::load] at the start of the lander. It begins the copy, also where
    /// EVT was made again: the old one is kept beside it, and none of its
    /// facts and places is in the new one. A copy that cannot be read is made anew.
    pub async fn open(hub: Arc<dyn Hub>, figures: &Figures) -> Result<Self> {
        let written = match hub.doc_get(HEAD).await? {
            None => {
                if begun(hub.as_ref()).await? {
                    // The head is lost, and what was acknowledged does not come again.
                    return Self::reload(hub, figures).await;
                }
                let made = evt_made(hub.as_ref()).await?;
                let mut head = Head::new(made);
                head.seats = seats(hub.as_ref(), made).await;
                hub.doc_create(HEAD, json!(head)).await
            }
            Some(saved) => {
                let Ok(old) = Head::read(saved.value.clone()) else {
                    return Self::reload(hub, figures).await;
                };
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
            Ok(_) | Err(HubError::Conflict { .. }) => Self::reload(hub, figures).await,
            Err(e) => Err(e.into()),
        }
    }

    /// [Self::saved], where each part of the index is there and unchanged too. Without one,
    /// no later page can be put away. A transient read error or repeated
    /// rotation leaves verification pending for the next maintenance pass.
    async fn whole(hub: Arc<dyn Hub>, figures: &Figures) -> Result<Self> {
        let mut remaining = figures.decision_recovery_tries.max(1);
        loop {
            let mut history = Self::saved(hub.clone(), figures).await?;
            let root = history.head.root.clone();
            let Err(e) = history.index.check(root.as_ref()).await else {
                return Ok(history);
            };
            if !unread::is_unreadable(&e) {
                // It shows no fault of the index. What rests on that part fails by itself.
                let why = crate::redact::redact(&e.to_string());
                tracing::warn!(%why, "the evidence index is not checked");
                history.verify_index = true;
                return Ok(history);
            }
            // Another instance can have made a new root since, and taken the old parts away.
            let now = hub.doc_get(HEAD).await?;
            if now.is_some_and(|doc| doc.revision == history.head_revision) {
                return Err(e);
            }
            remaining -= 1;
            if remaining == 0 {
                // The old root is gone. Take a fresh readable head and pages
                // without starting another traversal before readiness.
                let mut latest = Self::saved(hub, figures).await?;
                latest.verify_index = true;
                tracing::warn!("evidence index keeps changing, verification deferred");
                return Ok(latest);
            }
        }
    }

    /// [Self::load], where a head that cannot be read, or a page or a part of the index
    /// that it rests on, is made anew first.
    pub async fn reload(hub: Arc<dyn Hub>, figures: &Figures) -> Result<Self> {
        let mut history = Self::checked(hub, figures).await?;
        if !history.verify_index {
            history.try_recovery().await?;
        }
        Ok(history)
    }

    async fn checked(hub: Arc<dyn Hub>, figures: &Figures) -> Result<Self> {
        let why = match Self::whole(hub.clone(), figures).await {
            Err(e) if e.is::<Remade>() => return Err(e),
            Err(why) if unread::is_unreadable(&why) => why,
            loaded => return loaded,
        };
        let mended = match Box::pin(mend::mend(&hub, &why, figures)).await {
            Ok(how) => Some(how),
            // Another instance was first.
            Err(e) if matches!(e.downcast_ref(), Some(HubError::Conflict { .. })) => None,
            Err(e) => return Err(e.context(format!("{why:#}, and it is not rebuilt"))),
        };
        let mut history = Self::saved(hub, figures).await?;
        // A competing write does not prove that its index was repaired.
        history.verify_index = mended.is_none();
        history.mended = mended;
        Ok(history)
    }

    /// The document that was made anew for this one, and what the health check says of it.
    pub(crate) fn mended(&self) -> Option<(&'static str, &str)> {
        self.mended.as_deref().map(|how| (HEAD, how))
    }

    pub(crate) fn report_mend(&mut self, registry: &unread::Mended) {
        if let Some((name, how)) = self.mended() {
            registry.add(name, how);
            self.mended = None;
        }
    }

    /// A page is written before the head that counts it. A row the head does
    /// not count yet is delivered again. A counted one that is gone is an
    /// error: its place would read as passed.
    pub async fn load(hub: Arc<dyn Hub>, figures: &Figures) -> Result<Self> {
        let mut history = Self::saved(hub, figures).await?;
        history.try_recovery().await?;
        Ok(history)
    }

    /// A racing delivery also reloads the copy. Keep the retained read across
    /// that replacement, just as for a conflict on the marker itself.
    pub(crate) async fn refresh(&mut self, figures: &Figures) -> Result<()> {
        let saved = Self::checked(self.hub.clone(), figures).await?;
        self.adopt(saved)?;
        if !self.verify_index {
            self.try_recovery().await?;
        }
        Ok(())
    }

    pub(crate) async fn maintain(&mut self, figures: &Figures) -> Result<()> {
        self.collect_nodes().await;
        self.configure(figures);
        if self.verify_index {
            return self.refresh(figures).await;
        }
        if self.recovery_pending() || !self.head.archived {
            self.try_recovery().await?;
        }
        Ok(())
    }

    async fn saved(hub: Arc<dyn Hub>, figures: &Figures) -> Result<Self> {
        let saved = hub.doc_get(HEAD).await?.context("lost evidence head")?;
        let head = Head::read(saved.value)?;
        // Without the root no fact in the index is found, and its place would read as passed.
        ensure!(
            head.root.is_some() == (head.indexed > 0),
            "lost evidence: {} facts in the index, and its root is {}",
            head.indexed,
            if head.root.is_some() { "named" } else { "gone" }
        );
        // A row can be in two pages, where a reader that lost wrote it into the
        // earlier one. It counts in the later.
        let mut recent = BTreeMap::<u64, (String, Arc<Message>)>::new();
        let (mut page_revision, mut page) = (None, Vec::new());
        let mut lookup = RecentLookup::default();
        for id in &head.pages {
            let (rows, revision) = rows(hub.as_ref(), id).await?;
            let mut appendable = true;
            for row in &rows {
                let seq = place(row)?;
                if head.lacks(seq) {
                    appendable = false;
                    continue;
                }
                let m = Arc::new(fact(row)?);
                if let Some((_, old)) = recent.insert(seq, (id.clone(), m.clone())) {
                    ensure!(old == m, "conflicting evidence at EVT {seq}");
                }
            }
            // Another writer can publish these extra rows without changing
            // the page revision. Never overwrite them under a stale head.
            (page_revision, page) = if appendable {
                (Some(revision), rows)
            } else {
                (None, Vec::new())
            };
        }
        for (_, m) in recent.values() {
            lookup.add(m);
        }
        ensure!(
            head.indexed + recent.len() as u64 == head.facts,
            "lost evidence: {} and {} in the index of {} facts",
            recent.len(),
            head.indexed,
            head.facts
        );
        Ok(Self {
            page_size: serde_json::to_vec(&page_of(head.made, &page))?.len(),
            data: Snapshot {
                pin: Arc::new(()),
                index: Index::new(
                    hub.clone(),
                    figures.evidence_index_rows,
                    figures.evidence_index_cache,
                ),
                hub,
                #[cfg(test)]
                page_reads: 0,
                head,
                head_revision: saved.revision,
                lookup: Arc::new(lookup),
                recent: Arc::new(recent),
                read: Lately::new(figures.evidence_page_cache),
                shared: Default::default(),
                stored: Arc::default(),
                pending: Default::default(),
            },
            readers: Default::default(),
            figures: figures.clone(),
            health: None,
            verify_index: false,
            recovery: Default::default(),
            page_revision,
            page,
            mended: None,
        })
    }
}

impl Snapshot {
    /// The rows of an earlier page. One that the index does not name can be
    /// among them, but no place has two different ones.
    async fn page(&mut self, id: &str) -> Result<Page> {
        // Eviction and live resizing affect only completed pages. Each
        // waiter holds the cell, so cancellation leaves no abandoned load.
        let cell = {
            let mut pending = self.pending.lock().expect("pending evidence pages");
            if let Some(page) = self.read.get(id) {
                return Ok(page);
            }
            pending.retain(|_, cell| cell.strong_count() > 0);
            match pending.get(id).and_then(std::sync::Weak::upgrade) {
                Some(cell) => cell,
                None => {
                    let cell = Arc::new(tokio::sync::OnceCell::new());
                    pending.insert(id.into(), Arc::downgrade(&cell));
                    cell
                }
            }
        };
        cell.get_or_try_init(|| async {
            let page = self.load_page(id).await?;
            self.read.put(id, page.clone());
            Ok(page)
        })
        .await
        .cloned()
    }

    async fn load_page(&mut self, id: &str) -> Result<Page> {
        #[cfg(test)]
        {
            self.page_reads += 1;
        }
        let (rows, _) = rows(self.hub.as_ref(), id).await?;
        let mut facts = BTreeMap::new();
        for row in rows {
            let m = decode_row(row)?;
            let seq = m.place.seq;
            if let Some(old) = facts.insert(seq, Arc::new(m)) {
                ensure!(old == facts[&seq], "conflicting evidence at EVT {seq}");
            }
        }
        Ok(Arc::new(facts))
    }

    /// `known` with what these changes need beside it. Under a new index root what was known
    /// is selected again with them, so the rest of a look still reads each page once.
    /// What cannot be read is left out, so the changes before the first one that needs it can
    /// be judged. The view of that one reads it again and fails, and that ends the look.
    pub(crate) async fn select_changes(
        &mut self,
        mut known: Selection,
        repo: &str,
        changes: impl Iterator<Item = (u64, u64, Issues)>,
    ) -> Selection {
        let mut keys: BTreeSet<_> = changes
            .flat_map(|(pr, issue, issues)| wanted(repo, issue, pr, &issues))
            .collect();
        if known.root != self.head.root {
            keys.extend(std::mem::take(&mut known.subjects).into_keys());
        }
        keys.retain(|key| !known.subjects.contains_key(key));
        let (new, failed) = self.select_most(keys).await;
        if let Some(e) = failed {
            let why = crate::redact::redact(&format!("{e:#}"));
            tracing::warn!(repo, %why, "evidence of waiting changes not selected");
        }
        known.root = new.root;
        known.subjects.extend(new.subjects);
        known
    }

    async fn select(&mut self, keys: BTreeSet<String>) -> Result<Selection> {
        match self.select_most(keys).await {
            (_, Some(e)) => Err(e),
            (selected, None) => Ok(selected),
        }
    }

    /// The places of the indexed facts under a subject, each with its page.
    async fn indexed(&mut self, key: &str) -> Result<Vec<(u64, String)>> {
        let start = format!("{FACT}{key}!");
        let rows = self.index.under(self.head.root.as_ref(), &start).await?;
        rows.iter()
            .map(|(entry, page)| {
                let page = page.as_str().context("invalid evidence index")?;
                Ok((number(entry, '!')?, page.to_owned()))
            })
            .collect()
    }

    /// Visit each page once, using resident pages before misses can evict
    /// them. Only the requested messages survive eviction for this selection.
    /// With the first error come the subjects that are whole. After an error of
    /// the hub nothing more is asked.
    async fn select_most(&mut self, keys: BTreeSet<String>) -> (Selection, Option<anyhow::Error>) {
        let root = self.head.root.clone();
        let mut pages = BTreeMap::<String, Vec<(usize, u64)>>::new();
        // Each with its facts, or `None` once one of them cannot be read.
        let mut subjects = Vec::<(String, Option<Vec<Arc<Message>>>)>::new();
        let mut failed = None;
        let mut stopped = false;
        for key in keys {
            let shared = key
                .ends_with("#*")
                .then(|| self.shared.lock().expect("shared facts").get(&key).cloned())
                .flatten();
            if let Some(shared) = &shared
                && shared.whole
                && root.as_ref() == Some(&shared.root)
            {
                subjects.push((key, Some(shared.facts.values().cloned().collect())));
                continue;
            }
            if stopped {
                continue;
            }
            let places = match self.indexed(&key).await {
                Ok(places) => places,
                Err(e) => {
                    stopped = !unread::is_unreadable(&e);
                    failed.get_or_insert(e);
                    continue;
                }
            };
            let mut found = Vec::new();
            for (seq, page) in places {
                // The fact at a place never changes, only where the index has it.
                if let Some(m) = shared.as_ref().and_then(|shared| shared.facts.get(&seq)) {
                    found.push(m.clone());
                } else {
                    pages.entry(page).or_default().push((subjects.len(), seq));
                }
            }
            subjects.push((key, Some(found)));
        }
        let mut pages: Vec<_> = pages.into_iter().collect();
        pages.sort_by_cached_key(|(id, _)| !self.read.contains(id));
        for (id, places) in pages {
            let page = if stopped {
                None
            } else {
                match self.page(&id).await {
                    Ok(page) => Some(page),
                    Err(e) => {
                        stopped = !unread::is_unreadable(&e);
                        failed.get_or_insert(e);
                        None
                    }
                }
            };
            for (index, seq) in places {
                let m = page.as_ref().and_then(|page| page.get(&seq));
                if page.is_some() && m.is_none() {
                    failed.get_or_insert(anyhow::anyhow!("lost evidence at EVT {seq}"));
                }
                let facts = &mut subjects[index].1;
                match (m, facts.as_mut()) {
                    (Some(m), Some(facts)) => facts.push(m.clone()),
                    _ => *facts = None,
                }
            }
        }
        let whole = subjects.into_iter();
        let subjects: BTreeMap<_, _> = whole.filter_map(|(key, f)| Some((key, f?))).collect();
        if let Some(root) = &root {
            for (key, facts) in subjects.iter().filter(|(key, _)| key.ends_with("#*")) {
                // Bound and serialize outside the lock. A later snapshot can
                // publish while we read pages or size the facts.
                let newer =
                    |old: &SharedFacts| old.root != *root && old.head_revision < self.head_revision;
                if !self
                    .shared
                    .lock()
                    .expect("shared facts")
                    .get(key)
                    .is_none_or(newer)
                {
                    continue;
                }
                let (facts, whole) = newest(facts, SHARED_BYTES);
                let entry = SharedFacts {
                    root: root.clone(),
                    head_revision: self.head_revision,
                    facts: Arc::new(facts),
                    whole,
                };
                let mut shared = self.shared.lock().expect("shared facts");
                if shared.get(key).is_none_or(newer) {
                    let replaced = shared.insert(key.clone(), entry);
                    drop(shared);
                    drop(replaced);
                }
            }
        }
        (Selection { root, subjects }, failed)
    }

    async fn find(&mut self, wanted: &BTreeSet<String>) -> Result<BTreeMap<u64, Arc<Message>>> {
        self.find_selected(wanted, None).await
    }

    async fn find_selected(
        &mut self,
        wanted: &BTreeSet<String>,
        selected: Option<&Selection>,
    ) -> Result<BTreeMap<u64, Arc<Message>>> {
        let local;
        let selected = match selected {
            Some(s)
                if s.root == self.head.root
                    && wanted.iter().all(|k| s.subjects.contains_key(k)) =>
            {
                s
            }
            _ => {
                local = self.select(wanted.clone()).await?;
                &local
            }
        };
        let mut found = BTreeMap::new();
        for key in wanted {
            for m in &selected.subjects[key] {
                found.entry(m.place.seq).or_insert_with(|| m.clone());
            }
        }
        for subject in wanted {
            if let Some(places) = self.lookup.subjects.get(subject) {
                for seq in places {
                    found
                        .entry(*seq)
                        .or_insert_with(|| self.recent[seq].1.clone());
                }
            }
        }
        Ok(found)
    }

    async fn indexed_pull(&mut self, repo: &str, pr: u64) -> Result<Pull> {
        let key = pull_key(PULL, repo, Some(pr));
        let known = self.index.get(self.head.root.as_ref(), &key).await?;
        let known = known.map(serde_json::from_value).transpose();
        Ok(known.context("invalid evidence index")?.unwrap_or_default())
    }

    /// The pull requests of a repository that Forge has told of, each with the
    /// newest place that told of its head. `None`: it is over. That is said of
    /// `known` ones and of those told of lately.
    pub async fn told(&mut self, repo: &str, known: &[u64]) -> Result<BTreeMap<u64, Option<u64>>> {
        let recent = &self.lookup.pulls;
        let mut prs: BTreeSet<u64> = known.iter().copied().collect();
        prs.extend(recent.keys().filter(|(r, _)| r == repo).map(|(_, pr)| *pr));
        let open = pull_key(OPEN, repo, None);
        for (key, _) in self.index.under(self.head.root.as_ref(), &open).await? {
            prs.insert(number(&key, '#')?);
        }
        let mut told = BTreeMap::new();
        for pr in prs {
            let mut pull = self.indexed_pull(repo, pr).await?;
            if let Some(new) = self.lookup.pulls.get(&(repo.to_owned(), pr)) {
                pull.add(new);
            }
            if let Some(at) = pull.told() {
                told.insert(pr, at);
            }
        }
        Ok(told)
    }

    /// The task that Forge last named for this pull request.
    pub async fn task_of(&mut self, repo: &str, pr: u64) -> Result<Option<u64>> {
        let mut pull = self.indexed_pull(repo, pr).await?;
        if let Some(new) = self.lookup.pulls.get(&(repo.to_owned(), pr)) {
            pull.add(new);
        }
        Ok(pull.task())
    }

    /// Open pull requests of `repo` (excluding `skip`) that have an active Ready
    /// at their current head: `(pr, issue, head)` in ascending PR order.
    pub(crate) async fn ready_pulls(
        &mut self,
        repo: &str,
        skip: &BTreeSet<u64>,
    ) -> Result<Vec<(u64, u64, String)>> {
        if !self.head.writer_decisions {
            return Ok(Vec::new());
        }
        let mut prs = BTreeSet::new();
        for (r, pr) in self.lookup.pulls.keys() {
            if r == repo {
                prs.insert(*pr);
            }
        }
        let open = pull_key(OPEN, repo, None);
        for (key, _) in self.index.under(self.head.root.as_ref(), &open).await? {
            prs.insert(number(&key, '#')?);
        }
        for (_, m) in self.recent.values() {
            if m.env.kind == "evt.roles.ready"
                && let Some(a) = &m.env.about
                && a.repo.as_deref() == Some(repo)
                && let Some(pr) = a.pr.filter(|&pr| pr > 0)
            {
                prs.insert(pr);
            }
        }
        prs.retain(|pr| !skip.contains(pr));
        if prs.is_empty() {
            return Ok(Vec::new());
        }
        let mut candidates = Vec::new();
        let mut keys = BTreeSet::new();
        for pr in prs {
            let mut pull = self.indexed_pull(repo, pr).await?;
            if let Some(new) = self.lookup.pulls.get(&(repo.to_owned(), pr)) {
                pull.add(new);
            }
            if pull.told() == Some(None) {
                continue;
            }
            let task = pull.task();
            keys.insert(subject(Some(repo), Some(pr)));
            if let Some(task) = task {
                keys.insert(subject(Some(repo), Some(task)));
            }
            candidates.push((pr, task));
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let (selected, failed) = self.select_most(keys).await;
        if let Some(e) = failed {
            let why = crate::redact::redact(&format!("{e:#}"));
            tracing::warn!(repo, %why, "evidence of ready pull requests not selected");
        }
        let mut ready = Vec::new();
        for (pr, task) in candidates {
            let mut wanted = BTreeSet::from([subject(Some(repo), Some(pr))]);
            if let Some(task) = task {
                wanted.insert(subject(Some(repo), Some(task)));
            }
            if !wanted.iter().all(|k| selected.subjects.contains_key(k)) {
                continue;
            }
            let found = self.find_selected(&wanted, Some(&selected)).await?;
            let events: Vec<&Message> = found.values().map(Arc::as_ref).collect();
            let Ok(originals) = crate::evidence::originals(&events) else {
                continue;
            };
            if let Some((issue, head)) = ready_head(repo, pr, task, &originals) {
                ready.push((pr, issue, head));
            }
        }
        Ok(ready)
    }

    #[cfg(test)]
    pub(crate) fn read_counts(&self) -> (usize, usize) {
        (self.page_reads, self.index.reads)
    }

    pub fn through(&self) -> u64 {
        self.head.through
    }

    /// The EVT and the place up to which this copy has every event from the
    /// first, with no earlier EVT lost. `None` once an earlier EVT is gone.
    pub fn whole_through(&self) -> Option<(Time, u64)> {
        let head = &self.head;
        head.before.is_none().then(|| {
            let first = head.missing.first();
            let through = first.map_or(head.through, |&(a, _)| a - 1);
            (head.made, through)
        })
    }

    /// The facts that name this pull request, in the order of their places.
    pub async fn of_pull(&mut self, repo: &str, pr: u64) -> Result<Vec<Message>> {
        let wanted = BTreeSet::from([subject(Some(repo), Some(pr))]);
        Ok(self
            .find(&wanted)
            .await?
            .into_values()
            .map(Arc::unwrap_or_clone)
            .collect())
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

    pub fn made(&self) -> Time {
        self.head.made
    }
}

impl History {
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
    pub async fn take(&mut self, m: &Message, figures: &Figures) -> Result<bool> {
        self.configure(figures);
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
        // Only read ahead at the frontier. An unreadable place stays for the
        // normal delivery path. The kit still handles and acks each message.
        let mut facts = Vec::new();
        let mut added = Vec::new();
        let mut size = self.page_size;
        let mut fresh = self.page_revision.is_none();
        let mut next = None;
        for i in 0..figures.evidence_batch.max(1) {
            let current = next.as_ref().unwrap_or(m);
            if is_fact(current) {
                let value = row(current);
                let bytes = serde_json::to_vec(&value)?.len();
                let comma = usize::from(!added.is_empty() || !self.page.is_empty());
                if size + comma + bytes > figures.page_bytes {
                    if !added.is_empty() {
                        break;
                    }
                    fresh = true;
                    size = serde_json::to_vec(&page_of(head.made, &[]))?.len() + bytes;
                } else {
                    size += comma + bytes;
                }
                facts.push(current.clone());
                added.push(value);
            }
            if seq <= self.head.through {
                break;
            }
            head.through = current.place.seq;
            if i + 1 >= figures.evidence_batch || head.through == u64::MAX {
                break;
            }
            let at = Place::new(hub::EVENTS, head.through + 1);
            let Ok(Some(event)) = self.hub.read_at(&at).await else {
                break;
            };
            ensure!(event.place == at, "wrong EVT place");
            next = Some(event);
        }
        if head.through > seq && seq > self.head.through {
            same_evt(self.hub.as_ref(), head.made).await?;
        }
        if added.is_empty() {
            self.save_head(head).await?;
            return Ok(false);
        }

        let mut away = BTreeSet::new();
        let mut old = Nodes::new();
        let mut created = Nodes::new();
        if fresh {
            if head.pages.len() >= self.figures.evidence_head_pages.max(1) {
                (away, old) = self.put_away(&mut head, &mut created).await?;
            }
            head.pages.push(hub::new_id());
        }
        head.facts += facts.len() as u64;
        let id = head.pages.last().expect("page").clone();
        let revision = if fresh { None } else { self.page_revision };
        let mut rows = if fresh { Vec::new() } else { self.page.clone() };
        rows.extend(added.iter().cloned());
        let mut value = page_of(head.made, &[]);
        value["facts"] = Value::Array(rows);
        let name = format!("{PAGES}{id}");
        let written = match write(self.hub.as_ref(), &name, value, revision).await {
            Ok(revision) => revision,
            Err(e) => {
                self.index.forget(created).await;
                return Err(e.into());
            }
        };
        self.publish_index(head, created).await?;
        self.page_revision = Some(written);
        self.page_size = size;
        if fresh {
            self.page.clear();
        }
        if !away.is_empty() {
            Arc::make_mut(&mut self.recent).retain(|_, (page, _)| !away.contains(page));
            let mut lookup = RecentLookup::default();
            for (_, m) in self.recent.values() {
                lookup.add(m);
            }
            self.lookup = Arc::new(lookup);
        }
        self.page.extend(added);
        for fact in facts {
            Arc::make_mut(&mut self.lookup).add(&fact);
            Arc::make_mut(&mut self.recent).insert(fact.place.seq, (id.clone(), Arc::new(fact)));
        }
        self.retire(old).await;
        Ok(is_fact(m))
    }

    /// Move the first pages that this next head names into its index. A head
    /// from before there was one can name many: some go each time.
    async fn put_away(
        &mut self,
        head: &mut Head,
        created: &mut Nodes,
    ) -> Result<(BTreeSet<String>, Nodes)> {
        let count = self
            .figures
            .evidence_head_pages
            .max(1)
            .min(head.pages.len());
        let away: BTreeSet<String> = head.pages.drain(..count).collect();
        let of = |(page, _): &&(String, Arc<Message>)| away.contains(page);
        let facts = self.recent.values().filter(of);
        head.indexed += facts.clone().count() as u64;
        let mut changes = fact_rows(facts.map(|(page, m)| (page.as_str(), m.as_ref())));
        let new = pulls(self.recent.values().filter(of).map(|(_, m)| m.as_ref()));
        for (name, new) in new {
            let mut pull = self.indexed_pull(&name.0, name.1).await?;
            pull.add(&new);
            pull_rows(&mut changes, &name, &pull);
        }
        let old = self.stage_index(head, changes, created).await?;
        Ok((away, old))
    }

    async fn stage_index(
        &mut self,
        head: &mut Head,
        changes: Changes,
        created: &mut Nodes,
    ) -> Result<Nodes> {
        match self.index.stage(head.root.as_ref(), changes, created).await {
            Ok((root, old)) => {
                head.root = root;
                Ok(old)
            }
            Err(e) => {
                self.index.forget(std::mem::take(created)).await;
                Err(e)
            }
        }
    }

    async fn publish_index(&mut self, head: Head, created: Nodes) -> Result<()> {
        if let Err(e) = self.write_head(head).await {
            // A lost acknowledgement can mean the new root is already live.
            if matches!(e.downcast_ref(), Some(HubError::Conflict { .. })) {
                self.index.forget(created).await;
            }
            return Err(e);
        }
        Ok(())
    }

    /// Older writers put non-news under a repository or global wildcard.
    /// Preserve every page reference for mend, including unnamed gate evidence.
    async fn archive_controls(&mut self) -> Result<()> {
        let mut head = self.head.clone();
        let mut changes = Changes::new();
        let wildcard = self
            .index
            .walk(head.root.as_ref(), FACT, true, |key| key.contains("#*!"))
            .await?;
        let mut pages = BTreeMap::<&str, Vec<&str>>::new();
        for (key, page) in &wildcard {
            let id = page.as_str().context("invalid evidence index")?;
            pages.entry(id).or_default().push(key);
        }
        for (id, keys) in pages {
            let facts = self.page(id).await?;
            for key in keys {
                let seq = number(key, '!')?;
                let fact = facts
                    .get(&seq)
                    .with_context(|| format!("lost evidence at EVT {seq}"))?;
                if !is_news(fact) {
                    changes.insert(key.into(), None);
                    changes.insert(fact_key("archive", seq), Some(Value::from(id)));
                }
            }
        }
        let mut created = Nodes::new();
        let old = if changes.is_empty() {
            Nodes::new()
        } else {
            self.stage_index(&mut head, changes, &mut created).await?
        };
        // A scan can outlast many appends. Those appends do not affect
        // the migration if they still refer to the very same index.
        // Rebase before publication, keeping the latest tail and gaps.
        if let Err(e) = self.refresh_append().await {
            self.index.forget(created).await;
            return Err(e);
        }
        let root = head.root;
        head = self.head.clone();
        head.root = root;
        head.archived = true;
        self.publish_index(head, created).await?;
        self.retire(old).await;
        Ok(())
    }

    async fn refresh_append(&mut self) -> Result<()> {
        let latest = self
            .hub
            .doc_get(HEAD)
            .await?
            .context("lost evidence head")?;
        if latest.revision != self.head_revision {
            let saved = Self::saved(self.hub.clone(), &self.figures).await?;
            ensure!(
                saved.head.root == self.head.root && saved.head.indexed == self.head.indexed,
                "evidence index changed during control turn migration"
            );
            self.adopt(saved)?;
        }
        Ok(())
    }

    async fn save_head(&mut self, head: Head) -> Result<()> {
        self.write_head(head).await?;
        self.replace(Vec::new());
        Ok(())
    }

    async fn write_head(&mut self, head: Head) -> Result<()> {
        let value = serde_json::to_value(&head)?;
        let at = Some(self.head_revision);
        self.head_revision = write(self.hub.as_ref(), HEAD, value, at).await?;
        self.head = head;
        self.report_health();
        Ok(())
    }

    /// `issues`: what the forge's risk evidence names beside the task. Their
    /// own events count too, in any repository.
    pub async fn view(&mut self, t: Target<'_>, issues: Issues) -> Result<View> {
        if !self.head.writer_decisions {
            Box::pin(self.recover_decisions()).await?;
        }
        self.data.selected_view(t, issues, None).await
    }

    #[cfg(test)]
    async fn view_past(
        &mut self,
        t: Target<'_>,
        issues: Issues,
        read: Option<&(Lost, Turns)>,
        selected: Option<&Selection>,
    ) -> Result<View> {
        if !self.head.writer_decisions {
            self.recover_decisions().await?;
        }
        self.data.view_past(t, issues, read, selected).await
    }
}

impl Snapshot {
    async fn selected_view(
        &mut self,
        t: Target<'_>,
        issues: Issues,
        selected: Option<&Selection>,
    ) -> Result<View> {
        ensure!(
            self.head.writer_decisions,
            NotNow("writer decision recovery pending")
        );
        let keys = wanted(t.repo, t.issue, t.pr, &issues);
        let found = self.find_selected(&keys, selected).await?.into_values();
        let events: Vec<_> = found
            .filter(|m| concerns(m, t.repo, t.issue, t.pr) || names_one(m, &issues))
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
        Ok(View {
            repo: t.repo.into(),
            issue: t.issue,
            pr: t.pr,
            issues,
            events,
            passed,
            through: self.head.through,
            unproved: self.lost().map(|lost| format!("{lost} is lost")),
            stored: self.stored.clone(),
        })
    }

    /// [History::view] past what is lost, where nothing lost can be about the
    /// change. `read`: the turns of its task, read before this, and for what loss.
    pub(crate) async fn view_past(
        &mut self,
        t: Target<'_>,
        issues: Issues,
        read: Option<&(Lost, Turns)>,
        selected: Option<&Selection>,
    ) -> Result<View> {
        let mut view = self.selected_view(t, issues, selected).await?;
        let Some(lost) = self.lost() else {
            return Ok(view);
        };
        view.unproved = match read {
            Some((of, turns)) if *of == lost => loss::unproved(&lost, turns, &view.events),
            _ => Some(format!("{lost} was lost just now: the next look judges it")),
        };
        if view.unproved.is_none() {
            view.passed.extend(lost.ranges);
        }
        Ok(view)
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
#[derive(Clone)]
pub struct View {
    repo: String,
    issue: u64,
    pr: u64,
    pub issues: Issues,
    pub events: Vec<Arc<Message>>,
    pub passed: Vec<RangeInclusive<u64>>,
    pub through: u64,
    /// Why something that is lost can be about the change: nothing lands then.
    pub unproved: Option<String>,
    stored: Arc<Stored>,
}

impl View {
    /// The EVT place of the newest fact about this change in this view, or 0 if none.
    pub(crate) fn newest(&self) -> u64 {
        self.events.iter().map(|m| m.place.seq).max().unwrap_or(0)
    }

    /// Old evidence pages omit storage times. Recover them from the original
    /// EVT record where it is still retained, and verify its stream and body.
    /// Each place is asked for once, whatever the answer: the views of one copy share it.
    pub(crate) async fn restore_visit_times(&mut self, hub: &dyn Hub, made: Time) -> Result<()> {
        let missing =
            |m: &&mut Arc<Message>| m.accepted_at().is_none() && crate::evidence::visit_evidence(m);
        let stored = self.stored.clone();
        let unread = stored.fill(self.events.iter_mut().filter(missing));
        let mut unread = unread.into_iter().peekable();
        if unread.peek().is_none() {
            return Ok(());
        }
        same_evt(hub, made).await?;
        while unread.peek().is_some() {
            let _asking = stored.asking.lock().await;
            // Another view can have asked about them meanwhile.
            let part = stored.fill(unread.by_ref().take(TIMES_AT_ONCE));
            if part.is_empty() {
                continue;
            }
            let mut answers = Vec::new();
            let mut read: Result<()> = Ok(());
            for m in part {
                match hub.read_at(&m.place).await {
                    Ok(live) => {
                        let live = live.filter(|live| *live == **m);
                        let at = live.as_ref().and_then(Message::accepted_at);
                        answers.push((m.place.seq, (digest(m), at)));
                        if let Some(live) = live.filter(|live| live.accepted_at().is_some()) {
                            Arc::make_mut(m).place = live.place;
                        }
                    }
                    Err(e) => {
                        read = Err(e.into());
                        break;
                    }
                }
            }
            // Only then is each known to be of this EVT. Those before an error are kept too.
            same_evt(hub, made).await?;
            stored.known.lock().expect("storage times").extend(answers);
            read?;
        }
        Ok(())
    }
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

    /// The same change with no facts yet, for what comes after this view.
    pub(crate) fn onward(&self) -> Self {
        Self {
            repo: self.repo.clone(),
            issues: self.issues.clone(),
            events: Vec::new(),
            passed: Vec::new(),
            unproved: None,
            stored: self.stored.clone(),
            ..*self
        }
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
            news |= self.add(Arc::new(m));
        }
        Ok(news)
    }

    /// Take the event of the next place. `true`: it is about this change.
    fn add(&mut self, m: Arc<Message>) -> bool {
        let seq = m.place.seq;
        let news = self.concerns(&m);
        if news {
            self.events.push(m);
        } else {
            self.passed.push(seq..=seq);
        }
        self.through = seq;
        news
    }

    /// This view with what `tail` has past it, where any of that is about the change. `tail`
    /// leaves out no place from the end of this view on.
    pub(crate) fn with_news(&self, tail: &[Arc<Message>]) -> Option<Self> {
        let later = || tail.iter().filter(|m| m.place.seq > self.through);
        if !later().any(|m| self.concerns(m)) {
            return None;
        }
        let mut view = self.clone();
        for m in later() {
            view.add(m.clone());
        }
        Some(view)
    }
}

#[cfg(test)]
pub(crate) use tests::READS_AFTER;
#[cfg(test)]
mod tests;
