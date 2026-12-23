//! The lander's own copy of the EVT facts it judges by, at their original
//! places. EVT ages out (14 days in the kit's layout) and a landing needs
//! every place from the first, so each delivery is saved here before it is
//! acknowledged. A place never delivered stays missing and blocks a landing.
//!
//! No fact is ever dropped: a writer link or a label can count for a later
//! pull request of the same task. A full page is only put away: the [Index]
//! says where the facts of a subject are, and only those pages are read again.
use crate::{
    evidence::Target,
    risk::{Issues, short},
    visits::{Name, Pull},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, HubError, Message, Place, Revision, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::sync::Arc;

mod index;
use index::{Changes, Index, Lately, Old, Ref, WIDE};

const HEAD: &str = "doc.lander.evidence";
const PAGES: &str = "doc.lander.evidence.page.";

/// The head names this many pages itself, and their facts are in memory. The
/// next page moves them into the index.
const LISTED: usize = 16;
/// Pages kept in memory after a read, for the next look at the same asks.
const KEPT: usize = 32;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Head {
    /// When the hub made the EVT that every place here is of. It is asked
    /// for and saved before the first event is taken, and never changed.
    made: Time,
    /// Every place up to here was delivered or is in `missing`.
    through: u64,
    /// Places passed without a delivery, as inclusive ranges.
    missing: Vec<(u64, u64)>,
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
}

impl Head {
    fn new(made: Time) -> Self {
        Self {
            made,
            through: 0,
            missing: Vec::new(),
            root: None,
            pages: Vec::new(),
            facts: 0,
            indexed: 0,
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
    index: Index,
    /// The facts of the pages that the head names, each with its page.
    recent: BTreeMap<u64, (String, Message)>,
    /// The last page: its revision and its rows.
    page_revision: Option<Revision>,
    page: Vec<Value>,
    /// Earlier pages read lately.
    read: Lately<Arc<BTreeMap<u64, Message>>>,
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

fn pulls<'a>(facts: impl Iterator<Item = &'a Message>) -> BTreeMap<Name, Pull> {
    let mut pulls = BTreeMap::<Name, Pull>::new();
    for (name, pull) in facts.filter_map(Pull::of) {
        pulls.entry(name).or_default().add(&pull);
    }
    pulls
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
        // A row can be in two pages, where a reader that lost wrote it into the
        // earlier one. It counts in the later.
        let mut recent = BTreeMap::<u64, (String, Message)>::new();
        let (mut page_revision, mut page) = (None, Vec::new());
        for id in &head.pages {
            let (rows, revision) = rows(hub.as_ref(), id).await?;
            for row in &rows {
                let seq = place(row)?;
                if head.lacks(seq) {
                    continue;
                }
                let m = fact(row)?;
                if let Some((_, old)) = recent.insert(seq, (id.clone(), m.clone())) {
                    ensure!(old == m, "conflicting evidence at EVT {seq}");
                }
            }
            (page_revision, page) = (Some(revision), rows);
        }
        ensure!(
            head.indexed + recent.len() as u64 == head.facts,
            "lost evidence: {} and {} in the index of {} facts",
            recent.len(),
            head.indexed,
            head.facts
        );
        Ok(Self {
            index: Index::new(hub.clone(), WIDE),
            hub,
            head,
            head_revision: saved.revision,
            recent,
            page_revision,
            page,
            read: Lately::new(KEPT),
        })
    }

    /// The rows of an earlier page. One that the index does not name can be
    /// among them, but no place has two different ones.
    async fn page(&mut self, id: &str) -> Result<Arc<BTreeMap<u64, Message>>> {
        if let Some(known) = self.read.get(id) {
            return Ok(known);
        }
        let (rows, _) = rows(self.hub.as_ref(), id).await?;
        let mut facts = BTreeMap::new();
        for row in &rows {
            let m = fact(row)?;
            let seq = m.place.seq;
            if let Some(old) = facts.insert(seq, m) {
                ensure!(old == facts[&seq], "conflicting evidence at EVT {seq}");
            }
        }
        let facts = Arc::new(facts);
        self.read.put(id, facts.clone());
        Ok(facts)
    }

    /// The facts under any of these subjects, in the order of their places.
    /// Each place that the index names is there, or this is an error.
    async fn find(&mut self, wanted: &BTreeSet<String>) -> Result<BTreeMap<u64, Message>> {
        let mut pages = BTreeMap::<String, BTreeSet<u64>>::new();
        for subject in wanted {
            let start = format!("{FACT}{subject}!");
            for (key, page) in self.index.under(self.head.root.as_ref(), &start).await? {
                let page = page.as_str().context("invalid evidence index")?;
                let places = pages.entry(page.into()).or_default();
                places.insert(number(&key, '!')?);
            }
        }
        let mut found = BTreeMap::new();
        for (id, places) in pages {
            let facts = self.page(&id).await?;
            for seq in places {
                let m = facts.get(&seq);
                let m = m.with_context(|| format!("lost evidence at EVT {seq}"))?;
                found.insert(seq, m.clone());
            }
        }
        for (seq, (_, m)) in &self.recent {
            if subjects(m).iter().any(|s| wanted.contains(s)) {
                found.insert(*seq, m.clone());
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

    fn recent_pulls(&self) -> BTreeMap<Name, Pull> {
        pulls(self.recent.values().map(|(_, m)| m))
    }

    /// The pull requests of a repository that Forge has told of, each with the
    /// newest place that told of its head. `None`: it is over. That is said of
    /// `known` ones and of those told of lately.
    pub async fn told(&mut self, repo: &str, known: &[u64]) -> Result<BTreeMap<u64, Option<u64>>> {
        let recent = self.recent_pulls();
        let mut prs: BTreeSet<u64> = known.iter().copied().collect();
        prs.extend(recent.keys().filter(|(r, _)| r == repo).map(|(_, pr)| *pr));
        let open = pull_key(OPEN, repo, None);
        for (key, _) in self.index.under(self.head.root.as_ref(), &open).await? {
            prs.insert(number(&key, '#')?);
        }
        let mut told = BTreeMap::new();
        for pr in prs {
            let mut pull = self.indexed_pull(repo, pr).await?;
            if let Some(new) = recent.get(&(repo.to_owned(), pr)) {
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
        if let Some(new) = self.recent_pulls().get(&(repo.to_owned(), pr)) {
            pull.add(new);
        }
        Ok(pull.task())
    }

    pub fn through(&self) -> u64 {
        self.head.through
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
            let mut away = BTreeSet::new();
            let mut old = Old::new();
            if head.pages.is_empty() || !fits {
                if head.pages.len() >= LISTED {
                    (away, old) = self.put_away(&mut head).await?;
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
            self.recent.retain(|_, (page, _)| !away.contains(page));
            self.recent.insert(seq, (id, m.clone()));
            self.index.forget(old).await;
            return Ok(true);
        }
        self.save_head(head).await?;
        Ok(false)
    }

    /// Move the first pages that this next head names into its index. A head
    /// from before there was one can name many: some go each time.
    async fn put_away(&mut self, head: &mut Head) -> Result<(BTreeSet<String>, Old)> {
        let away: BTreeSet<String> = head.pages.drain(..LISTED).collect();
        let mut changes = Changes::new();
        let of = |(page, _): &&(String, Message)| away.contains(page);
        for (page, m) in self.recent.values().filter(of) {
            for subject in subjects(m) {
                let key = format!("{FACT}{subject}!{:020}", m.place.seq);
                changes.insert(key, Some(json!(page)));
            }
            head.indexed += 1;
        }
        let new = pulls(self.recent.values().filter(of).map(|(_, m)| m));
        for ((repo, pr), new) in new {
            let mut pull = self.indexed_pull(&repo, pr).await?;
            pull.add(&new);
            let open = matches!(pull.told(), Some(Some(_)));
            let key = pull_key(OPEN, &repo, Some(pr));
            changes.insert(key, open.then_some(Value::Bool(true)));
            changes.insert(pull_key(PULL, &repo, Some(pr)), Some(json!(pull)));
        }
        let (root, old) = self.index.update(head.root.as_ref(), changes).await?;
        head.root = root;
        Ok((away, old))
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
