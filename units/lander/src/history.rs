//! The lander's own copy of the EVT facts it judges by, at their original
//! places. EVT ages out (14 days in the kit's layout) and a landing needs
//! every place from the first, so each delivery is saved here before it is
//! acknowledged. A place never delivered stays missing and blocks a landing.
//!
//! No fact is ever dropped: a writer link or a label can count for a later
//! pull request of the same task. A full page is only put away. Its [Page]
//! says whose facts it holds, and it is read again when one of them is judged.
use crate::{
    evidence::Target,
    risk::{Issues, short},
    visits::{Name, Pull, Pulls},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, HubError, Message, Place, Revision, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::RangeInclusive;
use std::sync::Arc;

const HEAD: &str = "doc.lander.evidence";
const PAGES: &str = "doc.lander.evidence.page.";
const INDEX: &str = "doc.lander.evidence.index.";

/// The head names this many pages itself. The next one moves them into index
/// documents, so this bounds the head and what a start reads.
const LISTED: usize = 64;
/// Full pages kept in memory after a read, for the next look at the same asks.
const KEPT: usize = 32;
/// Room for what stands around the rows of an index document.
const FRAME: usize = 64;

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
    if let Some(hub::Seat::Worker { repo, issue, .. } | hub::Seat::Topic { repo, issue, .. }) =
        m.env.from_seat()
    {
        name(Some(&repo), Some(issue));
    }
    (home, named)
}

/// A subject in an index, `*` where a fact names no repository or no number.
/// Names that fall together here only cost a read.
fn subject(repo: Option<&str>, n: Option<u64>) -> String {
    let repo = repo.map_or_else(|| "*".into(), short);
    match n {
        Some(n) => format!("{repo}#{n}"),
        None => format!("{repo}#*"),
    }
}

/// Where a fact is found: under one of these for each change that it
/// [concerns], and for an issue's event under that issue.
fn subjects(m: &Message) -> Vec<String> {
    let (home, named) = names(m);
    if named.is_empty() {
        return vec![subject(home, None)];
    }
    let named = named.iter();
    named
        .map(|(r, n)| subject(r.as_deref(), Some(*n)))
        .collect()
}

/// What is known of a page without reading it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Page {
    id: String,
    /// The places of its facts. Another row in it was written by a reader that
    /// lost, and does not count.
    places: BTreeSet<u64>,
    subjects: BTreeSet<String>,
    pulls: Vec<(Name, Pull)>,
}

impl Page {
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            places: BTreeSet::new(),
            subjects: BTreeSet::new(),
            pulls: Vec::new(),
        }
    }

    fn add(&mut self, m: &Message) {
        self.places.insert(m.place.seq);
        self.subjects.extend(subjects(m));
        if let Some((name, pull)) = Pull::of(m) {
            match self.pulls.iter_mut().find(|(n, _)| *n == name) {
                Some((_, known)) => known.add(&pull),
                None => self.pulls.push((name, pull)),
            }
        }
    }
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
    /// The index documents, each with the [Page] of many full pages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    index: Vec<String>,
    /// Every page since, by its own id. The last one takes the next fact. A page
    /// or an index that no head names was written by a reader that lost.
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
            index: Vec::new(),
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
    /// All pages in order. The head names the last ones itself.
    pages: Vec<Page>,
    pulls: Pulls,
    /// The last page: its revision, its rows and those of its facts that count.
    page_revision: Option<Revision>,
    page: Vec<Value>,
    open: Arc<Vec<Message>>,
    /// Full pages read lately, the newest read last.
    read: VecDeque<(String, Arc<Vec<Message>>)>,
}

fn row(m: &Message) -> Value {
    json!({"seq": m.place.seq, "message": m.to_json()})
}

fn place(row: &Value) -> Result<u64> {
    row["seq"].as_u64().context("invalid evidence place")
}

fn fact(row: &Value) -> Result<Message> {
    let seq = place(row)?;
    let bytes = serde_json::to_vec(&row["message"])?;
    Message::decode(&bytes, Place::new(hub::EVENTS, seq))
        .map_err(|_| anyhow::anyhow!("invalid evidence at EVT {seq}"))
}

async fn rows(hub: &dyn Hub, id: &str) -> Result<(Vec<Value>, Revision)> {
    let doc = hub.doc_get(&format!("{PAGES}{id}")).await?;
    let doc = doc.with_context(|| format!("lost evidence page {id}"))?;
    let rows = doc.value["facts"].as_array();
    Ok((rows.context("invalid evidence page")?.clone(), doc.revision))
}

/// The pages of the index documents. That each page is still there is seen
/// without reading it.
async fn indexed(hub: &dyn Hub, head: &Head) -> Result<Vec<Page>> {
    let mut pages = Vec::new();
    if head.index.is_empty() {
        return Ok(pages);
    }
    for id in &head.index {
        let doc = hub.doc_get(&format!("{INDEX}{id}")).await?;
        let doc = doc.with_context(|| format!("lost evidence index {id}"))?;
        let part = Vec::<Page>::deserialize(&doc.value["pages"]);
        pages.extend(part.context("invalid evidence index")?);
    }
    let there: BTreeSet<_> = hub.doc_keys(PAGES).await?.into_iter().collect();
    for page in &pages {
        let id = &page.id;
        ensure!(
            there.contains(&format!("{PAGES}{id}")),
            "lost evidence page {id}"
        );
    }
    Ok(pages)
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
        let mut pages = indexed(hub.as_ref(), &head).await?;
        let first = pages.len();
        pages.extend(head.pages.iter().map(|id| Page::new(id)));
        // A row can be in two pages, where a reader that lost wrote it into the
        // earlier one. It counts in the later.
        let mut facts = BTreeMap::<u64, (usize, Message)>::new();
        let (mut page_revision, mut page) = (None, Vec::new());
        for (i, known) in pages.iter().enumerate().skip(first) {
            let (rows, revision) = rows(hub.as_ref(), &known.id).await?;
            for row in &rows {
                let seq = place(row)?;
                if head.lacks(seq) {
                    continue;
                }
                let m = fact(row)?;
                if let Some((_, old)) = facts.insert(seq, (i, m.clone())) {
                    ensure!(old == m, "conflicting evidence at EVT {seq}");
                }
            }
            (page_revision, page) = (Some(revision), rows);
        }
        let last = pages.len().saturating_sub(1);
        let mut open = Vec::new();
        for (i, m) in facts.into_values() {
            pages[i].add(&m);
            if i == last {
                open.push(m);
            }
        }
        let count: usize = pages.iter().map(|p| p.places.len()).sum();
        ensure!(
            count as u64 == head.facts,
            "lost evidence: {count} of {} facts",
            head.facts
        );
        let mut pulls = Pulls::default();
        for (name, pull) in pages.iter().flat_map(|p| &p.pulls) {
            pulls.add(name, pull);
        }
        Ok(Self {
            hub,
            head,
            head_revision: saved.revision,
            pages,
            pulls,
            page_revision,
            page,
            open: Arc::new(open),
            read: VecDeque::new(),
        })
    }

    /// The facts of one page.
    async fn page(&mut self, i: usize) -> Result<Arc<Vec<Message>>> {
        if i + 1 == self.pages.len() {
            return Ok(self.open.clone());
        }
        let page = &self.pages[i];
        let at = self.read.iter().position(|(id, _)| *id == page.id);
        let read = match at.and_then(|at| self.read.remove(at)) {
            Some(read) => read,
            None => {
                let (rows, _) = rows(self.hub.as_ref(), &page.id).await?;
                let mut facts = Vec::new();
                for row in &rows {
                    if page.places.contains(&place(row)?) {
                        facts.push(fact(row)?);
                    }
                }
                ensure!(
                    facts.len() == page.places.len(),
                    "lost evidence: {} of {} facts of page {}",
                    facts.len(),
                    page.places.len(),
                    page.id
                );
                (page.id.clone(), Arc::new(facts))
            }
        };
        let facts = read.1.clone();
        self.read.push_back(read);
        if self.read.len() > KEPT {
            self.read.pop_front();
        }
        Ok(facts)
    }

    /// The facts under any of these subjects, in the order of their places.
    async fn find(&mut self, wanted: &BTreeSet<String>) -> Result<BTreeMap<u64, Message>> {
        let mut found = BTreeMap::new();
        for i in 0..self.pages.len() {
            if self.pages[i].subjects.is_disjoint(wanted) {
                continue;
            }
            let facts = self.page(i).await?;
            let facts = facts.iter();
            let of = facts.filter(|m| subjects(m).iter().any(|s| wanted.contains(s)));
            found.extend(of.map(|m| (m.place.seq, m.clone())));
        }
        Ok(found)
    }

    pub fn through(&self) -> u64 {
        self.head.through
    }

    /// What Forge told of every pull request.
    pub fn pulls(&self) -> &Pulls {
        &self.pulls
    }

    /// The facts that name this pull request, in the order of their places.
    pub async fn of_pull(&mut self, repo: &str, pr: u64) -> Result<Vec<Message>> {
        let wanted = BTreeSet::from([subject(Some(repo), Some(pr))]);
        Ok(self.find(&wanted).await?.into_values().collect())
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
            let opens = head.pages.is_empty() || !fits;
            if opens {
                if head.pages.len() >= LISTED {
                    head.index.extend(self.put_away(page_bytes).await?);
                    head.pages.clear();
                }
                // Under a new id, so that two readers never write one page
                // from different heads. The head decides whose counts.
                head.pages.push(hub::new_id());
                rows = vec![row(m)];
                value = json!({"facts": rows});
                revision = None;
            }
            head.facts += 1;
            let id = head.pages.last().expect("page").clone();
            let name = format!("{PAGES}{id}");
            let written = write(self.hub.as_ref(), &name, value, revision).await?;
            self.save_head(head).await?;
            self.page_revision = Some(written);
            self.page = rows;
            if opens {
                self.pages.push(Page::new(&id));
                self.open = Arc::default();
            }
            self.pages.last_mut().expect("page").add(m);
            Arc::make_mut(&mut self.open).push(m.clone());
            if let Some((name, pull)) = Pull::of(m) {
                self.pulls.add(&name, &pull);
            }
            return Ok(true);
        }
        self.save_head(head).await?;
        Ok(false)
    }

    /// Write what is known of the pages that the head names into index
    /// documents, each up to the size of a page. The ids are for the next head.
    async fn put_away(&self, page_bytes: usize) -> Result<Vec<String>> {
        let most = page_bytes.saturating_sub(FRAME);
        let first = self.pages.len() - self.head.pages.len();
        let mut parts: Vec<Vec<&Page>> = Vec::new();
        let mut size = 0;
        for page in &self.pages[first..] {
            let bytes = serde_json::to_vec(page)?.len() + 1;
            size += bytes;
            match parts.last_mut().filter(|_| size <= most) {
                Some(part) => part.push(page),
                None => {
                    parts.push(vec![page]);
                    size = bytes;
                }
            }
        }
        let mut ids = Vec::new();
        for part in parts {
            let id = hub::new_id();
            let value = json!({"pages": part});
            self.hub.doc_create(&format!("{INDEX}{id}"), value).await?;
            ids.push(id);
        }
        Ok(ids)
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

    /// `issues`: what the forge's risk evidence names beside the task. Their
    /// own events count too, in any repository.
    pub async fn view(&mut self, t: Target<'_>, issues: Issues) -> Result<View> {
        let mut wanted: BTreeSet<_> = issues
            .iter()
            .map(|(repo, n)| subject(Some(repo), Some(*n)))
            .collect();
        for repo in [Some(t.repo), None] {
            for n in [Some(t.issue), Some(t.pr), None] {
                wanted.insert(subject(repo, n));
            }
        }
        let found = self.find(&wanted).await?.into_values();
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
        })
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
