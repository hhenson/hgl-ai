//! Open land asks. A request id replaces the retained note's stream and sequence.
use crate::git::full_head;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    About, Hub, Message,
    clock::{Time, compact},
    hub,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Why the lander cannot take an ask now. It says nothing of the ask, which can
/// be taken later (#3407).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotNow(pub &'static str);

impl std::fmt::Display for NotNow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for NotNow {}

const PENDING: NotNow = NotNow("settle the pending push first");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandAsk {
    pub repo: String,
    pub pr: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub head: String,
    #[serde(with = "compact")]
    pub asked_at: Time,
    pub request: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub under_way: bool,
}

// The hub may give a retry a new place after acknowledgment. The request is
// known even after a renewal, replacement, drop or settlement: here while its
// entry is open, then as a [Spent] document of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Accepted {
    seq: u64,
    intake: Time,
    fixed: Value,
    body: Value,
    /// The entry of an earlier ask that this one joined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    joined: Option<String>,
    /// That entry is a [Spent] one, so it is not among these.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    gone: bool,
}

/// What is kept of a request that the dispatch document no longer holds, under
/// its own id. It never changes, so whoever writes it writes the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Spent {
    seq: u64,
    intake: Time,
    /// Of the fixed envelope and the body.
    digest: String,
    /// The entry that took it: its own, or the one that it joined.
    entry: String,
}

/// The newest of a pull request's spent asks. It says which head is wanted
/// when an older ask comes after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Newest {
    pub seq: u64,
    request: String,
    entry: String,
    head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue: Option<u64>,
}

/// What the documents beside the queue say of one ask.
#[derive(Debug, Default)]
pub(crate) struct Past {
    pub spent: Option<Spent>,
    pub newest: Option<Newest>,
    /// The spent request that had the REQ place of this ask.
    pub place: Option<String>,
}

fn digest(fixed: &Value, body: &Value) -> String {
    format!("{:x}", Sha256::digest(json!([fixed, body]).to_string()))
}

impl Accepted {
    fn is(&self, m: &Message) -> bool {
        self.fixed == m.env.fixed() && self.body == m.body
    }

    pub(crate) fn pr(&self) -> Option<u64> {
        self.fixed["about"]["pr"].as_u64()
    }

    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    /// The life of the task that this ask names. `None`: the first, or not known to its sender.
    fn life(&self) -> Option<u64> {
        self.body["life"].as_u64()
    }

    fn entry(&self, id: &str) -> String {
        self.joined.clone().unwrap_or_else(|| id.into())
    }

    /// Of a request that opened an entry of its own.
    pub(crate) fn opened(&self) -> bool {
        self.joined.is_none()
    }

    /// The ask as it was first sent.
    pub(crate) fn asked(&self, repo: &str, id: &str) -> Option<LandAsk> {
        let ask = LandAsk::named(repo, id, &self.fixed["about"])?;
        let asked_at = self.intake;
        Some(LandAsk { asked_at, ..ask })
    }

    pub(crate) fn spent(&self, id: &str) -> Spent {
        Spent {
            seq: self.seq,
            intake: self.intake,
            digest: digest(&self.fixed, &self.body),
            entry: self.entry(id),
        }
    }

    pub(crate) fn newest(&self, id: &str) -> Newest {
        let about = &self.fixed["about"];
        Newest {
            seq: self.seq,
            request: id.into(),
            entry: self.entry(id),
            head: about["head"].as_str().unwrap_or_default().into(),
            issue: about["issue"].as_u64().filter(|i| Some(*i) != self.pr()),
        }
    }
}

impl Spent {
    /// The entry, if it was this very request.
    pub(crate) fn entry_of(self, m: &Message) -> Option<String> {
        (self.digest == digest(&m.env.fixed(), &m.body)).then_some(self.entry)
    }
}

/// What can still be read of a saved queue, row by row (hgl-ai#4581).
#[derive(Debug, Default)]
pub(crate) struct Readable {
    /// In dispatch order, each with its request in `accepted`.
    pub asks: Vec<LandAsk>,
    pub accepted: BTreeMap<String, Accepted>,
    /// Each part that is not among these, and why.
    pub dropped: Vec<String>,
}

impl Readable {
    pub(crate) fn of(repo: &str, value: &Value) -> Self {
        let mut read = Self::default();
        read.take_accepted(repo, &value["accepted"]);
        read.take_asks(repo, &value["asks"]);
        read
    }

    fn take_accepted(&mut self, repo: &str, rows: &Value) {
        let Some(rows) = rows.as_object() else {
            self.dropped.push("accepted: it is not an object".into());
            return;
        };
        let mut places = BTreeSet::new();
        for (id, row) in rows {
            let one = |row: &Value| -> Result<Accepted> {
                let accepted = Accepted::deserialize(row)?;
                // Whether the entry that it joined is here is known only after the last.
                let alone = Accepted {
                    gone: true,
                    ..accepted.clone()
                };
                Queue::places(repo, &BTreeMap::from([(id.clone(), alone)]))?;
                Ok(accepted)
            };
            match one(row) {
                Ok(accepted) if places.insert(accepted.seq) => {
                    self.accepted.insert(id.clone(), accepted);
                }
                Ok(_) => {
                    let why = format!("accepted {id}: another request has its place");
                    self.dropped.push(why);
                }
                Err(e) => self.dropped.push(format!("accepted {id}: {e:#}")),
            }
        }
        let held: BTreeSet<String> = self.accepted.keys().cloned().collect();
        for accepted in self.accepted.values_mut() {
            accepted.gone |= accepted.joined.as_ref().is_some_and(|e| !held.contains(e));
        }
    }

    fn take_asks(&mut self, repo: &str, rows: &Value) {
        let Some(rows) = rows.as_array() else {
            self.dropped.push("asks: it is not a list".into());
            return;
        };
        for (i, row) in rows.iter().enumerate() {
            let one = || -> Result<Vec<LandAsk>> {
                let one = entries(repo, &json!({"repo":repo,"asks":[row]}))?;
                Queue::check_asks(&one, &self.accepted)?;
                let known = |a: &LandAsk| a.pr == one[0].pr || a.request == one[0].request;
                ensure!(!self.asks.iter().any(known), "an earlier row is of it");
                Ok(one)
            };
            match one() {
                Ok(one) => self.asks.extend(one),
                Err(e) => self.dropped.push(format!("asks row {}: {e:#}", i + 1)),
            }
        }
        let accepted = &self.accepted;
        self.asks.sort_by_key(|a| accepted[&a.request].seq);
    }
}

/// Private dispatch state. The public queue is a sorted projection and
/// cannot be used to recover delivery order or an outstanding withdrawal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Queue {
    repo: String,
    asks: Vec<LandAsk>,
    through: u64,
    accepted: BTreeMap<String, Accepted>,
    dropping: Option<LandAsk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    Landed,
    Dropped,
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withdrawal {
    Removed,
    Reconcile,
}

const PUBLIC: &str = "doc.lander.queue.";

/// Who may ask, as the hub has it (contracts/lander/hub.toml).
fn may_ask(sender: &str) -> bool {
    matches!(sender, "coordinator" | "owner" | "operator")
}

fn check_land(fixed: &Value, body: &Value) -> Result<()> {
    let about = &fixed["about"];
    ensure!(
        about["pr"].as_u64().is_some_and(|n| n > 0)
            && about
                .get("issue")
                .is_none_or(|i| i.as_u64().is_some_and(|n| n > 0)),
        "invalid task binding"
    );
    ensure!(
        fixed["kind"] == "req.lander.land" && fixed["v"] == 1,
        "invalid Land request"
    );
    // The console and Slack asked before the owner unit did. Their saved asks are
    // read again; [may_ask] has who is taken now.
    let sender = fixed["sender"].as_str();
    ensure!(
        sender.is_some_and(|s| may_ask(s) || matches!(s, "console" | "slack")),
        "unauthorized Land sender"
    );
    ensure!(
        crate::schema::accepts("req.lander.land.v1", body),
        "invalid Land body"
    );
    ensure!(
        body.get("life")
            .is_none_or(|life| life.as_u64().is_some_and(|n| n > 0)),
        "invalid task life"
    );
    Ok(())
}

pub(crate) fn token(repo: &str) -> Result<String> {
    ensure!(hub::is_repo(repo), "invalid queue repository");
    hub::key_token(repo).map_err(anyhow::Error::msg)
}

pub(crate) fn spent_key(repo: &str, id: &str) -> Result<String> {
    ensure!(hub::is_id(id), "invalid Land id");
    Ok(format!("doc.lander.spent.{}.{id}", token(repo)?))
}

/// The documents that say that a `queue-renew` refused an ask, whose request no other document
/// has to know.
pub(crate) fn lost_under(repo: &str) -> Result<String> {
    Ok(format!("doc.lander.lost.{}.", token(repo)?))
}

/// The documents of the lost asks whose refusal is still to be stated.
pub(crate) fn owed_under(repo: &str) -> Result<String> {
    Ok(format!("doc.lander.owed.{}.", token(repo)?))
}

/// How many names one request can have ([spare_key]).
pub(crate) const SPARES: u32 = 100;

/// `spare`: counts from 1 the names that are used where those before cannot be read. An ID has
/// no dot.
pub(crate) fn spare_key(under: &str, id: &str, spare: u32) -> Result<String> {
    ensure!(hub::is_id(id), "invalid Land id");
    Ok(match spare {
        0 => format!("{under}{id}"),
        n => format!("{under}{id}.{n}"),
    })
}

/// The request that a name under `under` is for, if [spare_key] makes that name.
pub(crate) fn spare_id<'a>(under: &str, key: &'a str) -> Option<&'a str> {
    let name = key.strip_prefix(under)?;
    let id = match name.split_once('.') {
        Some((id, spare)) => {
            let n: u32 = spare.parse().ok()?;
            // As it is written: no zero before it.
            if !(1..SPARES).contains(&n) || n.to_string() != spare {
                return None;
            }
            id
        }
        None => name,
    };
    Some(id).filter(|id| hub::is_id(id))
}

pub(crate) fn place_key(repo: &str, seq: u64) -> Result<String> {
    Ok(format!("doc.lander.place.{}.{seq}", token(repo)?))
}

pub(crate) fn newest_key(repo: &str, pr: u64) -> Result<String> {
    Ok(format!("doc.lander.newest.{}.{pr}", token(repo)?))
}

pub(crate) fn judgement_key(repo: &str, pr: u64) -> Result<String> {
    ensure!(pr > 0, "invalid pull request");
    Ok(format!("doc.lander.judgement.{}.{pr}", token(repo)?))
}

pub(crate) fn told_key(repo: &str, pr: u64) -> Result<String> {
    ensure!(pr > 0, "invalid pull request");
    Ok(format!("doc.lander.told.{}.{pr}", token(repo)?))
}

pub(crate) fn public_key(repo: &str) -> Result<String> {
    Ok(format!("{PUBLIC}{}", token(repo)?))
}

fn entries(repo: &str, value: &Value) -> Result<Vec<LandAsk>> {
    ensure!(
        value.is_object() && hub::is_repo(repo) && value["repo"] == repo,
        "wrong queue"
    );
    let mut prs = BTreeSet::new();
    let mut ids = BTreeSet::new();
    value["asks"]
        .as_array()
        .context("missing queue entries")?
        .iter()
        .map(|row| {
            ensure!(
                row.is_object() && row.get("issue").is_none_or(Value::is_u64),
                "invalid queue entry shape"
            );
            let a = LandAsk::deserialize(row)?;
            ensure!(
                a.repo == repo
                    && a.pr > 0
                    && a.issue.is_none_or(|i| i > 0 && i != a.pr)
                    && prs.insert(a.pr)
                    && full_head(&a.head)
                    && hub::is_id(&a.request)
                    && ids.insert(a.request.clone())
                    && a.revision > 0,
                "invalid queue entry"
            );
            Ok(a)
        })
        .collect()
}

/// The error of a saved document names the part at fault, a field of it (hgl-ai#4371).
pub(crate) fn in_part<T>(name: &str, read: Result<T>) -> Result<T> {
    read.with_context(|| format!("part `{name}`"))
}

/// Read a public queue for display. A train can have several active asks.
pub fn read_document(repo: &str, value: &Value) -> Result<Vec<LandAsk>> {
    ensure!(
        crate::schema::accepts("doc.lander.queue.v1", value),
        "invalid queue document"
    );
    let asks = entries(repo, value)?;
    ensure!(
        asks.is_sorted_by_key(|a| (a.asked_at, a.pr)),
        "unsorted queue"
    );
    Ok(asks)
}

#[derive(Debug, Serialize)]
pub struct PendingLandAsk {
    #[serde(flatten)]
    pub entry: LandAsk,
    pub age_seconds: u64,
    pub overdue: bool,
}

impl PendingLandAsk {
    /// Show the full identity needed to withdraw this entry.
    pub fn line(&self) -> String {
        let a = &self.entry;
        format!(
            "{}#{} at {} age {} (request {}, revision {}){}{}",
            a.repo,
            a.pr,
            a.head,
            format_age(self.age_seconds),
            a.request,
            a.revision,
            if a.under_way { " under way" } else { "" },
            if self.overdue { " overdue" } else { "" }
        )
    }
}

fn format_age(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3_600;
    let minutes = seconds % 3_600 / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// Read only the public views. Age every row at the same hub clock reading. One
/// older than `overdue` seconds is overdue.
pub async fn read_pending(
    hub: &dyn Hub,
    repo: Option<&str>,
    overdue: u32,
) -> Result<Vec<PendingLandAsk>> {
    let mut asks = Vec::new();
    if let Some(repo) = repo {
        if let Some(doc) = hub.doc_get(&public_key(repo)?).await? {
            asks = read_document(repo, &doc.value)?;
        }
    } else {
        for key in hub.doc_keys(PUBLIC).await? {
            let part = key.strip_prefix(PUBLIC).context("wrong queue key")?;
            let repo = hub::read_key_token(part).map_err(anyhow::Error::msg)?;
            let doc = hub.doc_get(&key).await?.context("missing listed queue")?;
            asks.extend(read_document(&repo, &doc.value)?);
        }
    }
    Ok(pending(asks, hub.clock().now(), overdue))
}

fn pending(mut asks: Vec<LandAsk>, now: Time, overdue: u32) -> Vec<PendingLandAsk> {
    asks.sort_by(|a, b| (a.asked_at, &a.repo, a.pr).cmp(&(b.asked_at, &b.repo, b.pr)));
    asks.into_iter()
        .map(|entry| {
            let age_seconds = (now - entry.asked_at).num_seconds().max(0) as u64;
            PendingLandAsk {
                entry,
                age_seconds,
                overdue: age_seconds > overdue.into(),
            }
        })
        .collect()
}

impl LandAsk {
    /// The ask with this request, by the pull request, head and issue that a row or an
    /// envelope names. It is for an event about it, and is no entry of a queue.
    pub(crate) fn named(repo: &str, request: &str, about: &Value) -> Option<Self> {
        let pr = about["pr"].as_u64().filter(|pr| *pr > 0)?;
        let head = about["head"].as_str().filter(|head| full_head(head))?;
        let issue = about["issue"].as_u64();
        Some(Self {
            repo: repo.into(),
            pr,
            issue: issue.filter(|issue| *issue > 0 && *issue != pr),
            head: head.into(),
            asked_at: compact::deserialize(&about["asked_at"]).unwrap_or(Time::UNIX_EPOCH),
            request: request.into(),
            revision: 1,
            under_way: false,
        })
    }

    /// The entry after an attempt at this revision that did not land.
    pub(crate) fn waits_again(mut self, tried: u64) -> Result<Self> {
        self.revision = self.revision.max(tried);
        self.bump()?;
        self.under_way = false;
        Ok(self)
    }

    pub fn task(&self) -> u64 {
        self.issue.unwrap_or(self.pr)
    }

    /// Preserve the same binding on gate requests and the landed event.
    pub fn about(&self) -> About {
        About {
            repo: Some(self.repo.clone()),
            pr: Some(self.pr),
            issue: self.issue,
            head: Some(self.head.clone()),
            ..Default::default()
        }
    }

    fn bump(&mut self) -> Result<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .context("entry revision exhausted")?;
        Ok(())
    }
    pub fn matches_item(&self, item: &Value) -> bool {
        item["repo"] == self.repo
            && item["pr"] == self.pr
            && item["head"] == self.head
            && item["id"] == self.request
            && item["at"] == self.revision
    }
}

impl Queue {
    pub fn new(repo: &str) -> Result<Self> {
        ensure!(hub::is_repo(repo), "invalid queue repository");
        Ok(Self {
            repo: repo.into(),
            asks: vec![],
            through: 0,
            accepted: BTreeMap::new(),
            dropping: None,
        })
    }

    /// Of rows that were read one by one ([Readable]).
    pub(crate) fn of(
        repo: &str,
        asks: Vec<LandAsk>,
        accepted: BTreeMap<String, Accepted>,
        dropping: Option<LandAsk>,
    ) -> Self {
        Self {
            repo: repo.into(),
            asks,
            through: accepted.values().map(|a| a.seq).max().unwrap_or(0),
            accepted,
            dropping,
        }
    }

    pub(crate) fn revise_member(&mut self, id: &str) -> Result<Option<&LandAsk>> {
        let Some(ask) = self
            .asks
            .iter_mut()
            .find(|a| a.request == id && !a.under_way)
        else {
            return Ok(None);
        };
        ask.bump()?;
        Ok(Some(ask))
    }

    pub fn asks(&self) -> &[LandAsk] {
        &self.asks
    }

    /// What this request asked for, while the queue still has it, also after its entry left.
    pub(crate) fn asked(&self, id: &str) -> Option<LandAsk> {
        self.accepted.get(id)?.asked(&self.repo, id)
    }

    pub fn restore(repo: &str, value: &Value) -> Result<Self> {
        ensure!(value.is_object(), "it is not an object");
        let named = match value["repo"] == repo {
            true => Ok(()),
            false => Err(anyhow::anyhow!("it does not name {repo}")),
        };
        in_part("repo", named)?;
        let asks = in_part("asks", entries(repo, value))?;
        let through = value["through"].as_u64().context("no REQ position");
        let through = in_part("through", through)?;
        let accepted = BTreeMap::<String, Accepted>::deserialize(&value["accepted"]);
        let accepted = in_part("accepted", accepted.map_err(Into::into))?;
        let places = in_part("accepted", Self::places(repo, &accepted))?;
        let last = match places.last().copied().unwrap_or(0) == through {
            true => Ok(()),
            false => Err(anyhow::anyhow!("not the last place of `accepted`")),
        };
        in_part("through", last)?;
        in_part("asks", Self::check_asks(&asks, &accepted))?;
        let dropping = in_part("dropping", Self::drop_target(value, &asks))?;
        Ok(Self {
            repo: repo.into(),
            asks,
            through,
            accepted,
            dropping,
        })
    }

    /// The REQ place of each accepted request.
    fn places(repo: &str, accepted: &BTreeMap<String, Accepted>) -> Result<BTreeSet<u64>> {
        let mut places = BTreeSet::new();
        for (id, r) in accepted {
            check_land(&r.fixed, &r.body)?;
            ensure!(
                hub::is_id(id)
                    && r.fixed["id"] == *id
                    && r.fixed["about"]["repo"] == repo
                    && r.fixed["about"]["head"].as_str().is_some_and(full_head)
                    && r.seq > 0
                    && r.joined
                        .as_ref()
                        .is_none_or(|e| e != id && (r.gone || accepted.contains_key(e)))
                    && places.insert(r.seq),
                "invalid accepted Land request"
            );
        }
        Ok(places)
    }

    fn check_asks(asks: &[LandAsk], accepted: &BTreeMap<String, Accepted>) -> Result<()> {
        ensure!(
            asks.iter().filter(|a| a.under_way).count() <= 1,
            "multiple active pushes"
        );
        ensure!(
            asks.iter()
                .all(|a| accepted.get(&a.request).is_some_and(|r| {
                    let about = &r.fixed["about"];
                    about["pr"] == a.pr
                        && about["head"] == a.head
                        && about["issue"].as_u64().unwrap_or(a.pr) == a.task()
                        && r.intake.timestamp() == a.asked_at.timestamp()
                })),
            "missing or inconsistent Land history"
        );
        ensure!(
            asks.windows(2)
                .all(|w| accepted[&w[0].request].seq < accepted[&w[1].request].seq),
            "invalid dispatch order"
        );
        Ok(())
    }

    /// The entry whose drop waits for its push to be settled.
    pub(crate) fn drop_target(value: &Value, asks: &[LandAsk]) -> Result<Option<LandAsk>> {
        let drop_state = value.get("dropping").context("missing drop state")?;
        let dropping = Option::<LandAsk>::deserialize(drop_state)?;
        if let Some(target) = &dropping {
            ensure!(
                drop_state.is_object() && target.under_way && asks.contains(target),
                "drop target changed"
            );
        }
        Ok(dropping)
    }

    fn display_order(&self) -> Vec<&LandAsk> {
        let mut sorted: Vec<_> = self.asks.iter().collect();
        sorted.sort_by_key(|a| (a.asked_at, a.pr));
        sorted
    }

    pub fn document(&self) -> Value {
        json!({"repo":self.repo,"asks":self.display_order()})
    }

    /// Whether this very request was taken and is still held here. The journal
    /// also knows the spent ones.
    pub fn accepted(&self, m: &Message) -> bool {
        self.accepted.get(&m.env.id).is_some_and(|a| a.is(m))
    }

    pub(crate) fn holds(&self, request: &str) -> bool {
        self.accepted.contains_key(request)
    }

    /// Take out requests that no open entry needs, the `most` oldest. One stays
    /// until it is in the `saved` queue: before that it was not taken. The one at
    /// `through` stays too, so that a restart can check the position, and the one
    /// that has the owner's word for an open entry ([Self::word]) or its life ([Self::life]).
    pub(crate) fn compact(&mut self, saved: &Queue, most: usize) -> BTreeMap<String, Accepted> {
        let mut open: BTreeSet<_> = self.asks.iter().map(|a| &a.request).collect();
        let words = self.asks.iter().filter_map(|a| self.worded(&a.request));
        open.extend(words.map(|(id, _)| id));
        let lives = self.asks.iter().filter_map(|a| self.lived(&a.request));
        open.extend(lives.map(|(id, _)| id));
        let spent = self
            .accepted
            .iter()
            .filter(|(id, a)| !open.contains(id) && a.seq != self.through && saved.holds(id));
        let mut spent: Vec<_> = spent.map(|(id, a)| (a.seq, id.clone())).collect();
        spent.sort_unstable();
        spent.truncate(most);
        let spent = spent.into_iter();
        let spent = spent.filter_map(|(_, id)| self.accepted.remove_entry(&id));
        let spent: BTreeMap<_, _> = spent.collect();
        for a in self.accepted.values_mut() {
            a.gone |= a.joined.as_ref().is_some_and(|e| spent.contains_key(e));
        }
        spent
    }

    /// The entry that took this request, by its own request, even if it has
    /// left since. `None` for a request that is not held here.
    pub fn entry_of<'a>(&'a self, request: &'a str) -> Option<&'a str> {
        let a = self.accepted.get(request)?;
        Some(a.joined.as_deref().unwrap_or(request))
    }

    /// The newest request of this entry that brought the owner's word. Only the
    /// coordinator asks by itself.
    fn worded(&self, entry: &str) -> Option<(&String, &Accepted)> {
        let all = self.accepted.iter();
        all.filter(|(id, a)| a.entry(id) == entry && a.fixed["sender"] != "coordinator")
            .max_by_key(|(_, a)| a.seq)
    }

    /// Who brought the owner's word for this entry, and the thread it rests on.
    /// It is for the record, and stands for no evidence.
    pub fn word(&self, entry: &str) -> Option<String> {
        let (_, a) = self.worded(entry)?;
        let sender = a.fixed["sender"].as_str()?;
        Some(match a.body["thread"].as_str() {
            Some(thread) => format!("{sender}, thread {thread}"),
            None => sender.into(),
        })
    }

    /// The request of this entry that names the greatest life, its own or one that joined it.
    fn lived(&self, entry: &str) -> Option<(&String, &Accepted)> {
        let all = self.accepted.iter();
        all.filter(|(id, a)| a.life().is_some() && a.entry(id) == entry)
            .max_by_key(|(_, a)| (a.life(), a.seq))
    }

    /// The life of the task that the gates of this entry name (hgl-ai#5194). An ask that names
    /// none or an older one takes nothing back.
    pub fn life(&self, entry: &str) -> Option<u64> {
        self.lived(entry)?.1.life()
    }

    /// The entry whose push is not settled yet.
    pub fn active(&self) -> Option<&LandAsk> {
        self.asks.iter().find(|a| a.under_way)
    }

    /// Fold each accepted ID once. While a push is unresolved, settle it
    /// before accepting a replacement or another dispatch.
    pub fn apply(&mut self, m: &Message, intake: Time) -> Result<()> {
        self.apply_after(m, intake, Past::default())
    }

    /// [Self::apply], with what is kept of this request and of its pull request
    /// beside the queue.
    pub(crate) fn apply_after(&mut self, m: &Message, intake: Time, past: Past) -> Result<()> {
        let env = &m.env;
        ensure!(env.check().is_ok(), "invalid Land request");
        let fixed = env.fixed();
        check_land(&fixed, &m.body)?;
        ensure!(
            m.place.stream == hub::memory::REQUESTS && m.place.seq > 0,
            "invalid REQ position"
        );
        let about = env.about.as_ref().context("missing target")?;
        ensure!(about.repo.as_ref() == Some(&self.repo), "wrong repository");
        let pr = about.pr.context("missing PR")?;
        let head = about.head.as_ref().context("missing head")?;
        ensure!(full_head(head), "invalid Land head");
        let issue = about.issue.filter(|i| *i != pr);
        ensure!(pr > 0 && issue != Some(0), "invalid task binding");
        let seq = m.place.seq;
        // The original of a place is known also once it is spent.
        let mut held = self.accepted.iter();
        let other = past.place.is_some_and(|id| id != env.id)
            || held.any(|(id, a)| a.seq == seq && *id != env.id);
        let prior = self.accepted.get(&env.id).map(|a| a.spent(&env.id));
        if let Some(prior) = prior.or(past.spent) {
            ensure!(
                prior.digest == digest(&fixed, &m.body),
                "Land ID names another request"
            );
            ensure!(
                (m.place.seq == prior.seq && intake == prior.intake) || (seq > prior.seq && !other),
                "conflicting REQ delivery"
            );
            return Ok(());
        }
        ensure!(may_ask(&env.sender), "unauthorized Land sender");
        ensure!(!other, "conflicting REQ delivery");
        // Before the ask is judged: the push can end the entry it would meet.
        ensure!(!self.asks.iter().any(|a| a.under_way), PENDING);
        if let Some(current) = self.asks.iter().find(|a| a.pr == pr) {
            ensure!(current.issue == issue, "task binding changed");
        }
        // One that the lander stopped over comes again behind newer ones. The
        // newest ask for a pull request says which head is wanted.
        let held = self.accepted.iter().filter(|(_, a)| a.pr() == Some(pr));
        let held = held.map(|(id, a)| a.newest(id));
        let newer = held.chain(past.newest).filter(|n| n.seq > seq);
        let mut joined = None;
        if let Some(newer) = newer.max_by_key(|n| n.seq) {
            ensure!(
                newer.head == *head && newer.issue == issue,
                "a newer ask for this pull request was taken: {}",
                newer.request
            );
            // Its entry can have left since.
            joined = Some(newer.entry);
        }
        if let Some(current) = self.asks.iter_mut().find(|a| a.pr == pr && a.head == *head) {
            current.bump()?;
            joined = Some(current.request.clone());
        } else if joined.is_none() {
            self.asks.retain(|ask| ask.pr != pr);
            self.asks.push(LandAsk {
                repo: self.repo.clone(),
                pr,
                issue,
                head: head.clone(),
                asked_at: Time::from_timestamp(intake.timestamp(), 0)
                    .expect("whole second of valid intake"),
                request: env.id.clone(),
                revision: 1,
                under_way: false,
            });
        }
        self.through = self.through.max(seq);
        let gone = joined.as_ref().is_some_and(|e| !self.holds(e));
        self.accepted.insert(
            env.id.clone(),
            Accepted {
                seq,
                intake,
                fixed,
                body: m.body.clone(),
                joined,
                gone,
            },
        );
        let accepted = &self.accepted;
        self.asks.sort_by_key(|a| accepted[&a.request].seq);
        Ok(())
    }

    /// One attempt at a time. An entry that waits for evidence does not hold
    /// up a later one that has it.
    pub fn begin(&mut self, expected: &LandAsk) -> Result<LandAsk> {
        ensure!(self.active().is_none(), "queue front changed");
        let i = self.position(expected)?;
        self.asks[i].bump()?;
        self.asks[i].under_way = true;
        Ok(self.asks[i].clone())
    }

    fn position(&self, expected: &LandAsk) -> Result<usize> {
        self.asks
            .iter()
            .position(|a| a == expected)
            .context("queue entry changed")
    }

    /// Whether this entry can be refused. A push must be settled first.
    pub fn refusable(&self, expected: &LandAsk) -> Result<()> {
        ensure!(!expected.under_way, PENDING);
        self.position(expected).map(drop)
    }

    /// A refused entry leaves the queue.
    pub fn refuse(&mut self, expected: &LandAsk) -> Result<()> {
        self.refusable(expected)?;
        self.asks.retain(|a| a != expected);
        Ok(())
    }

    /// An override landed this head, so no entry of it is needed any more, `but` one.
    /// An entry for another head has not what it asked for: it is judged, and refused.
    pub(crate) fn landed(&mut self, pr: u64, head: &str, but: Option<&str>) {
        let same = |a: &LandAsk| a.pr == pr && a.head == head;
        self.asks
            .retain(|a| !same(a) || a.under_way || but == Some(a.request.as_str()));
    }

    /// Reconcile against fenced Git history before this transition. A
    /// successful move still owes its landed event even if a drop arrived.
    pub fn settle(&mut self, expected: &LandAsk, landed: bool) -> Result<Settlement> {
        ensure!(expected.under_way, "attempt changed");
        let i = self.position(expected).context("attempt changed")?;
        if landed || self.dropping.is_some() {
            self.dropping = None;
            self.asks.remove(i);
            Ok(if landed {
                Settlement::Landed
            } else {
                Settlement::Dropped
            })
        } else {
            self.asks[i].bump()?;
            self.asks[i].under_way = false;
            Ok(Settlement::Retry)
        }
    }

    /// The entry whose drop waits for its push to be settled.
    pub(crate) fn dropping(&self) -> Option<&LandAsk> {
        self.dropping.as_ref()
    }

    /// Match before reconciliation, while the revision is still the one
    /// named by the operator. Save the obligation with the active entry.
    pub fn withdraw(&mut self, item: &Value) -> Result<Withdrawal> {
        let i = self
            .asks
            .iter()
            .position(|a| a.matches_item(item))
            .context("entry changed")?;
        if self.asks[i].under_way {
            self.dropping = Some(self.asks[i].clone());
            return Ok(Withdrawal::Reconcile);
        }
        self.asks.remove(i);
        Ok(Withdrawal::Removed)
    }

    pub fn pending(&self, now: Time, overdue: u32) -> Vec<PendingLandAsk> {
        pending(self.asks.clone(), now, overdue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Place;

    fn ask(seq: u64, id: &str, pr: u64, life: Option<u64>) -> Message {
        let mut m = Message::decode(
            include_bytes!(
                "../../../contracts/lander/req.lander.land.v1.examples/ok/reopened-task.json"
            ),
            Place::new(hub::memory::REQUESTS, seq),
        )
        .unwrap();
        m.env.id = id.into();
        let about = m.env.about.as_mut().unwrap();
        (about.pr, about.issue) = (Some(pr), Some(pr + 100));
        m.body = match life {
            Some(life) => json!({"life":life}),
            None => json!({}),
        };
        m
    }

    /// hgl-ai#5194: absent, then 57, then 42.
    #[test]
    fn an_entry_keeps_the_greatest_life_through_compaction_restore_and_renewal() -> Result<()> {
        let intake = Time::UNIX_EPOCH;
        let mut queue = Queue::new("demo")?;
        for (seq, id, life, kept) in [
            (1, "own", None, None),
            (2, "later", Some(57), Some(57)),
            (3, "older", Some(42), Some(57)),
            (4, "none", None, Some(57)),
        ] {
            queue.apply(&ask(seq, id, 1, life), intake)?;
            assert_eq!(queue.life("own"), kept, "{id}");
        }
        assert_eq!(queue.asks().len(), 1);
        // The queue moves on, so that no request stays for its place alone.
        queue.apply(&ask(5, "other", 2, Some(3)), intake)?;
        let saved = queue.clone();
        let spent = queue.compact(&saved, 32);
        assert_eq!(spent.keys().collect::<Vec<_>>(), ["none", "older"]);
        assert_eq!(queue.life("own"), Some(57));
        assert_eq!(queue.life("other"), Some(3));

        let mut value = json!(queue);
        let restored = Queue::restore("demo", &value)?;
        assert_eq!(restored, queue);
        assert_eq!(restored.life("own"), Some(57));
        // The public queue does not name it.
        assert!(!queue.document().to_string().contains("life"));

        let read = Readable::of("demo", &value);
        assert!(read.dropped.is_empty(), "{:?}", read.dropped);
        let renewed = Queue::of("demo", read.asks, read.accepted, None);
        assert_eq!(renewed.life("own"), Some(57));

        value["accepted"]["later"]["body"]["life"] = json!(0);
        assert!(Queue::restore("demo", &value).is_err());
        Ok(())
    }
}
