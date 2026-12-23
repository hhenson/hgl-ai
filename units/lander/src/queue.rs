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
use std::collections::{BTreeMap, BTreeSet};

const OVERDUE_AFTER: u64 = 30 * 60;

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

// The hub may give a retry a new place after acknowledgment. Keep the
// immutable request even after a renewal, replacement, drop or settlement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Accepted {
    seq: u64,
    intake: Time,
    fixed: Value,
    body: Value,
    /// The entry of an earlier ask that this one joined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    joined: Option<String>,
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
    ensure!(
        matches!(
            fixed["sender"].as_str(),
            Some("coordinator" | "console" | "slack" | "operator")
        ),
        "unauthorized Land sender"
    );
    ensure!(
        crate::schema::accepts("req.lander.land.v1", body),
        "invalid Land body"
    );
    Ok(())
}

pub(crate) fn token(repo: &str) -> Result<String> {
    ensure!(hub::is_repo(repo), "invalid queue repository");
    hub::key_token(repo).map_err(anyhow::Error::msg)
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
    let mut active = false;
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
                    && a.revision > 0
                    && !(active && a.under_way),
                "invalid queue entry"
            );
            active |= a.under_way;
            Ok(a)
        })
        .collect()
}

/// Read a public queue for display. The active ask can sort after another
/// entry when both arrived in one second.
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

/// Read only the public views. Age every row at the same hub clock reading.
pub async fn read_pending(hub: &dyn Hub, repo: Option<&str>) -> Result<Vec<PendingLandAsk>> {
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
    Ok(pending(asks, hub.clock().now()))
}

fn pending(mut asks: Vec<LandAsk>, now: Time) -> Vec<PendingLandAsk> {
    asks.sort_by(|a, b| (a.asked_at, &a.repo, a.pr).cmp(&(b.asked_at, &b.repo, b.pr)));
    asks.into_iter()
        .map(|entry| {
            let age_seconds = (now - entry.asked_at).num_seconds().max(0) as u64;
            PendingLandAsk {
                entry,
                age_seconds,
                overdue: age_seconds > OVERDUE_AFTER,
            }
        })
        .collect()
}

impl LandAsk {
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

    pub fn asks(&self) -> &[LandAsk] {
        &self.asks
    }

    pub fn restore(repo: &str, value: &Value) -> Result<Self> {
        let asks = entries(repo, value)?;
        let through = value["through"].as_u64().context("missing REQ position")?;
        let accepted = BTreeMap::<String, Accepted>::deserialize(&value["accepted"])?;
        let mut places = BTreeSet::new();
        for (id, r) in &accepted {
            check_land(&r.fixed, &r.body)?;
            ensure!(
                hub::is_id(id)
                    && r.fixed["id"] == *id
                    && r.fixed["about"]["repo"] == repo
                    && r.fixed["about"]["head"].as_str().is_some_and(full_head)
                    && r.seq > 0
                    && r.joined
                        .as_ref()
                        .is_none_or(|e| e != id && accepted.contains_key(e))
                    && places.insert(r.seq),
                "invalid accepted Land request"
            );
        }
        ensure!(
            places.last().copied().unwrap_or(0) == through
                && asks
                    .iter()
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
        let drop_state = value.get("dropping").context("missing drop state")?;
        let dropping = Option::<LandAsk>::deserialize(drop_state)?;
        if let Some(target) = &dropping {
            ensure!(
                drop_state.is_object() && target.under_way && asks.contains(target),
                "drop target changed"
            );
        }
        Ok(Self {
            repo: repo.into(),
            asks,
            through,
            accepted,
            dropping,
        })
    }

    fn display_order(&self) -> Vec<&LandAsk> {
        let mut sorted: Vec<_> = self.asks.iter().collect();
        sorted.sort_by_key(|a| (a.asked_at, a.pr));
        sorted
    }

    pub fn document(&self) -> Value {
        json!({"repo":self.repo,"asks":self.display_order()})
    }

    /// Whether this very request was taken, even if its entry has left since.
    pub fn accepted(&self, m: &Message) -> bool {
        self.accepted
            .get(&m.env.id)
            .is_some_and(|a| a.fixed == m.env.fixed() && a.body == m.body)
    }

    /// The entry that took this request, by its own request, even if it has
    /// left since.
    pub fn entry_of<'a>(&'a self, request: &'a str) -> Option<&'a str> {
        let a = self.accepted.get(request)?;
        Some(a.joined.as_deref().unwrap_or(request))
    }

    /// The entry whose push is not settled yet.
    pub fn active(&self) -> Option<&LandAsk> {
        self.asks.iter().find(|a| a.under_way)
    }

    /// Fold each accepted ID once. While a push is unresolved, settle it
    /// before accepting a replacement or another dispatch.
    pub fn apply(&mut self, m: &Message, intake: Time) -> Result<()> {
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
        if let Some(prior) = self.accepted.get(&env.id) {
            ensure!(
                prior.fixed == fixed && prior.body == m.body,
                "Land ID names another request"
            );
            ensure!(
                (m.place.seq == prior.seq && intake == prior.intake)
                    || (m.place.seq > prior.seq
                        && !self.accepted.values().any(|other| other.seq == m.place.seq)),
                "conflicting REQ delivery"
            );
            return Ok(());
        }
        let seq = m.place.seq;
        ensure!(
            !self.accepted.values().any(|other| other.seq == seq),
            "conflicting REQ delivery"
        );
        // Before the ask is judged: the push can end the entry it would meet.
        ensure!(!self.asks.iter().any(|a| a.under_way), PENDING);
        if let Some(current) = self.asks.iter().find(|a| a.pr == pr) {
            ensure!(current.issue == issue, "task binding changed");
        }
        // One that the lander stopped over comes again behind newer ones. The
        // newest ask for a pull request says which head is wanted.
        let newer = self.accepted.iter();
        let newer = newer.filter(|(_, a)| a.seq > seq && a.fixed["about"]["pr"] == pr);
        let mut joined = None;
        if let Some((id, a)) = newer.max_by_key(|(_, a)| a.seq) {
            let of = &a.fixed["about"];
            ensure!(
                of["head"] == *head && of["issue"].as_u64().filter(|i| *i != pr) == issue,
                "a newer ask for this pull request was taken: {id}"
            );
            // Its entry can have left since.
            joined = self.entry_of(id).map(str::to_owned);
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
        self.accepted.insert(
            env.id.clone(),
            Accepted {
                seq,
                intake,
                fixed,
                body: m.body.clone(),
                joined,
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

    pub fn pending(&self, now: Time) -> Vec<PendingLandAsk> {
        pending(self.asks.clone(), now)
    }
}
