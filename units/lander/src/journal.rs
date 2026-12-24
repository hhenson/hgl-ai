//! The service record, private to the lander. One outstanding dispatch per repo.
//! The queue and record share a kit lease. The Git mark fences remote pushes.
use crate::{
    attempt::{self, Answer, Attempt, By, Land},
    count::{Counted, Fate},
    landing::{Remotes, Staged},
    overrides::{Aside, Outcome as Said},
    queue::{self, Accepted, LandAsk, Newest, NotNow, Past, Queue, Spent, Withdrawal},
    review_judge::{Judgement, Outcome},
    review_policy::{MAX_STAGES, is_id},
    settings::Figures,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Draft, Hub, HubError, Lease, LeaseError, Message, Time, fenced_write, hub, lock_acquire,
    lock_get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GateUnit {
    pub unit: String,
    pub platforms: Vec<String>,
}

/// The work that proved one target on one platform: its EVT places and the
/// revision of each record behind them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Proved {
    unit: String,
    platform: String,
    build: u64,
    verdict: u64,
    records: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub ask: LandAsk,
    pub staged: Staged,
    /// The authoritative primary's identity. A copy can share its marks.
    primary: String,
    pub mark: String,
    /// The attempt's own name, in its mark commit and in the forge's log.
    pub nonce: String,
    /// What changed, by the rules. The landed event names it, if it is a unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<GateUnit>,
    /// All that was proved, which can be more than what changed. A record from
    /// before this field has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    proofs: Vec<Proved>,
    /// The designer's read, of a change of the contracts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<crate::contract_read::Read>,
    /// By the rules alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<Judgement>,
    /// By an override, which has none of the evidence above (#4327).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    overridden: Option<Overridden>,
    state: State,
}

/// `override merge`: who asked and why, and what the landed event says of it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Overridden {
    /// The override's own ID. The record's `ask` has it as its request, and is
    /// no entry of the queue.
    pub request: String,
    pub by: String,
    pub reason: String,
    /// Each prerequisite that did not hold, as `evt.lander.landed.v1` has it.
    pub unmet: Vec<Value>,
    /// Every unit that the change touches.
    pub units: Vec<GateUnit>,
}

/// How an `override merge` ended. It is kept under the override's ID: the kit can
/// run the way again before it has recorded the answer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Merged {
    Landed {
        set_aside: Vec<String>,
        after: Value,
    },
    Refused(String),
}

fn merged_key(request: &str) -> Result<String> {
    ensure!(hub::is_id(request), "invalid override id");
    Ok(format!("doc.lander.merge.{request}"))
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Dispatched,
    Landed,
    Missed,
    Finished,
}

impl Record {
    /// Check the persisted evidence without rerunning a newer policy.
    fn valid_success(&self) -> bool {
        let Some(review) = &self.review else {
            return false;
        };
        if review.revision.is_none_or(|n| n == 0) {
            return false;
        }
        let (rule, path, stages) = match &review.outcome {
            Outcome::Holds { rule, path, stages } => (rule, path, stages),
            Outcome::Waived { tier } => return (1..=3).contains(tier),
            _ => return false,
        };
        let mut names = BTreeSet::new();
        let mut receipts = BTreeSet::new();
        is_id(rule)
            && is_id(path)
            && (1..=MAX_STAGES).contains(&stages.len())
            && stages.iter().all(|s| {
                is_id(&s.stage)
                    && names.insert(&s.stage)
                    && s.seq > 0
                    && receipts.insert(s.seq)
                    && hub::Seat::from_key(&s.seat).is_ok()
                    && crate::evidence::family(&s.family)
                    && hub::is_model(&s.model)
            })
    }

    /// Each target on each platform once, with the changed one on all of its own.
    fn valid_proofs(&self) -> bool {
        let named: BTreeSet<_> = self.proofs.iter().map(|p| (&p.unit, &p.platform)).collect();
        let Some(changed) = &self.unit else {
            return false;
        };
        self.proofs.is_empty()
            || named.len() == self.proofs.len()
                && self
                    .proofs
                    .iter()
                    .all(|p| p.build > 0 && p.verdict > p.build && !p.records.is_empty())
                && changed
                    .platforms
                    .iter()
                    .all(|platform| named.contains(&(&changed.unit, platform)))
    }

    /// By the rules with their evidence, or by an override with none.
    fn valid_ground(&self) -> bool {
        match &self.overridden {
            None => self.valid_proofs() && self.valid_success(),
            Some(o) => {
                o.request == self.ask.request
                    && self.unit.is_none()
                    && self.review.is_none()
                    && self.read.is_none()
                    && self.proofs.is_empty()
            }
        }
    }

    fn by_rules(&self) -> bool {
        self.overridden.is_none()
    }

    /// The outcome of an override that landed.
    fn merged(&self, o: &Overridden) -> Merged {
        let text = |line: &Value, k: &str| line[k].as_str().unwrap_or_default().to_owned();
        let unmet = o.unmet.iter();
        Merged::Landed {
            set_aside: unmet
                .map(|l| format!("{}: {}", text(l, "name"), text(l, "record")))
                .collect(),
            after: json!({
                "merge":self.staged.merge,
                "previous_main":self.staged.main,
                "units":o.units
            }),
        }
    }

    fn outstanding(&self) -> bool {
        matches!(self.state, State::Dispatched | State::Landed)
    }

    fn validate(&self, repo: &str) -> Result<()> {
        let a = &self.ask;
        let s = &self.staged;
        ensure!(
            a.repo == repo
                && a.under_way
                && a.revision > 0
                && hub::is_id(&a.request)
                && hub::is_id(&self.primary)
                && hub::is_id(&self.nonce)
                && a.pr > 0
                && a.issue.is_none_or(|i| i > 0 && i != a.pr)
                && a.pr == s.pr
                && a.head == s.head
                && s.main != s.head
                && s.merge != s.main
                && s.merge != s.head
                && [&s.merge, &s.main, &s.head, &s.tree, &self.mark]
                    .iter()
                    .all(|id| crate::git::full_head(id))
                && self.valid_ground(),
            "invalid landing record"
        );
        self.landed()?;
        Ok(())
    }
}

mod gate;
mod landed;
pub use gate::{Asked, Gate, Work, Works};
pub(crate) use gate::{current_visit, platforms};
pub(crate) use landed::landed_id;

const UNSETTLED: &str = "an earlier push is not settled";
const OTHER_PRIMARY: &str = "attempt is not bound to this primary";

/// The last entry an override dropped. The kit can run the way again.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Dropped {
    by: String,
    ask: LandAsk,
    /// What [Journal::set_aside] answered. The kit can ask again before it has
    /// recorded that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aside: Option<Value>,
}

/// Why the last attempt holds up the others, with the operator's way past it.
#[derive(Debug)]
pub struct Stuck(String);

impl std::fmt::Display for Stuck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Stuck {}

/// A head whose entry an operator dropped (#3384). A request that was sent
/// before the drop can still come: the coordinator's count no more, until the
/// branch has left the head and is pushed to it again after this EVT place.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Fence {
    pr: u64,
    task: u64,
    head: String,
    after: u64,
    /// When the hub made the EVT of that place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    made: Option<Time>,
}

/// How many spent requests, and how many fences, one write moves out of the
/// dispatch document. It ends well inside a lease, and each write that holds
/// makes the document of an earlier lander smaller.
const MOVED: usize = 32;

/// The documents of a pull request's fences.
fn fences_key(repo: &str, pr: u64) -> Result<String> {
    Ok(format!("doc.lander.fence.{}.{pr}.", queue::token(repo)?))
}

impl Fence {
    fn key(&self, repo: &str) -> Result<String> {
        let under = fences_key(repo, self.pr)?;
        Ok(format!("{under}{}.{}", self.task, self.head))
    }
}

/// Write a document that never changes.
async fn write_once(hub: &dyn Hub, key: &str, value: Value) -> Result<()> {
    match hub.doc_create(key, value.clone()).await {
        Ok(_) => Ok(()),
        Err(HubError::Conflict { .. }) => {
            let same = hub.doc_get(key).await?.is_some_and(|d| d.value == value);
            ensure!(same, "conflicting document {key}");
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// A refusal decided and not yet known to be stated. It is saved before its
/// event is sent: from then on this ask can only end.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Refusal {
    ask: LandAsk,
    body: Value,
}

/// All that one fenced write replaces.
#[derive(Clone)]
struct Kept {
    queue: Queue,
    attempt: Option<Record>,
    dropped: Option<Dropped>,
    fences: Vec<Fence>,
    refusal: Option<Refusal>,
    counted: Counted,
}

impl Kept {
    /// Only an earlier drop of the same head is replaced: this one can be
    /// a stale head, and the branch still at another dropped one (#3468).
    fn fence(&mut self, ask: &LandAsk, tail: &hub::StreamState) {
        let fence = Fence {
            pr: ask.pr,
            task: ask.task(),
            head: ask.head.clone(),
            after: tail.last,
            made: Some(tail.created),
        };
        let same = |f: &Fence| (f.pr, f.task, &f.head) == (fence.pr, fence.task, &fence.head);
        self.fences.retain(|f| !same(f));
        self.fences.push(fence);
    }
}

/// What this lander knows of its own outstanding push.
enum Sent {
    /// Nothing: another run of the lander made the attempt.
    Lost,
    /// It stopped before the push.
    No,
    /// It pushed. The forge's own reason, where one came.
    Yes(Option<attempt::Refusal>),
}

/// The active entry, a pending withdrawal and the attempt share the same
/// lease revision. A takeover fences even a delayed write from an old holder.
pub struct Journal {
    hub: Arc<dyn Hub>,
    lease: Lease,
    repo: String,
    kept: Kept,
    published: bool,
    sent: Sent,
    count_first: u32,
}

/// State an event once under its id. What an earlier copy says is checked:
/// ids are shared with every other sender, and with the notes.
async fn state_once(hub: &dyn Hub, event: Draft) -> Result<()> {
    let id = event.id.clone().context("missing event id")?;
    let says = |m: &Message| {
        m.env.id == id
            && m.place.stream == hub::EVENTS
            && m.env.sender == "lander"
            && m.env.kind == event.kind
            && m.env.v == event.v
            && m.env.about == event.about
            && m.body == event.body
    };
    let conflict = || format!("conflicting {} event", event.kind);
    let prior = hub.fetch(&id).await?;
    if let Some(prior) = prior.filter(|m| m.place.stream == hub::EVENTS) {
        ensure!(says(&prior), conflict());
        return Ok(());
    }
    let sent = hub.publish(event.clone()).await?;
    if sent.duplicate {
        let prior = hub.read_at(&sent.place).await?;
        ensure!(prior.is_some_and(|m| says(&m)), conflict());
    }
    Ok(())
}

impl Journal {
    pub async fn acquire(
        hub: Arc<dyn Hub>,
        repo: &str,
        holder: &str,
        ttl: chrono::Duration,
    ) -> Result<Self> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let lease = lock_acquire(hub.clone(), &name, holder, ttl).await?;
        let kept = match Self::restore(repo, lease.value()) {
            Ok(kept) => kept,
            Err(err) => {
                lease.release().await?;
                return Err(err);
            }
        };
        let mut journal = Self {
            hub,
            lease,
            repo: repo.into(),
            kept,
            published: false,
            sent: Sent::Lost,
            count_first: Figures::default().attempts_counted,
        };
        if let Err(err) = journal.publish_queue().await {
            journal.release().await?;
            return Err(err);
        }
        Ok(journal)
    }

    /// When the lease that another holder has now ends.
    pub async fn held_until(hub: &dyn Hub, repo: &str) -> Result<Option<Time>> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        Ok(lock_get(hub, &name).await?.map(|r| r.until))
    }

    fn restore(repo: &str, value: &Value) -> Result<Kept> {
        if value == &json!({}) {
            return Ok(Kept {
                queue: Queue::new(repo)?,
                attempt: None,
                dropped: None,
                fences: Vec::new(),
                refusal: None,
                counted: Counted::default(),
            });
        }
        let queue = Queue::restore(repo, value)?;
        let raw = value.get("attempt").context("missing dispatch state")?;
        let attempt: Option<Record> = serde_json::from_value(raw.clone())?;
        ensure!(
            serde_json::to_value(&attempt)? == *raw,
            "invalid journal shape"
        );
        if let Some(record) = &attempt {
            record.validate(repo)?;
        }
        Self::check_front(&queue, attempt.as_ref())?;
        let part = |name: &str| value.get(name).cloned().unwrap_or_default();
        let refusal: Option<Refusal> = serde_json::from_value(part("refusal"))?;
        if let Some(r) = &refusal {
            queue.refusable(&r.ask).context("invalid saved refusal")?;
        }
        Ok(Kept {
            queue,
            attempt,
            dropped: serde_json::from_value(part("dropped"))?,
            fences: match value.get("fences") {
                Some(fences) => serde_json::from_value(fences.clone())?,
                None => Vec::new(),
            },
            refusal,
            counted: match value.get("counted") {
                Some(counted) => serde_json::from_value(counted.clone())?,
                None => Counted::default(),
            },
        })
    }

    fn check_front(queue: &Queue, attempt: Option<&Record>) -> Result<()> {
        let active = queue.active();
        // An override has no entry, and leaves those of the queue as they are.
        let by_entry = attempt.filter(|r| r.outstanding() && r.by_rules());
        let expected = by_entry.map(|r| &r.ask);
        ensure!(active == expected, "attempt does not match active entry");
        Ok(())
    }

    pub fn queue(&self) -> &Queue {
        &self.kept.queue
    }
    pub fn record(&self) -> Option<&Record> {
        self.kept.attempt.as_ref()
    }
    /// Whether an attempt waits to be settled against Git.
    pub fn outstanding(&self) -> bool {
        self.record().is_some_and(Record::outstanding)
    }
    /// The first attempts, and what became of each.
    pub fn counted(&self) -> &Counted {
        &self.kept.counted
    }
    /// Count this many attempts from now on.
    pub fn count_first(&mut self, attempts: u32) {
        self.count_first = attempts;
    }
    /// The entry whose refusal is not stated yet.
    pub fn refusing(&self) -> Option<&LandAsk> {
        self.kept.refusal.as_ref().map(|r| &r.ask)
    }
    pub async fn release(self) -> Result<bool> {
        Ok(self.lease.release().await?)
    }
    /// When the lease ends, unless it is refreshed.
    pub fn until(&self) -> Time {
        self.lease.record().until
    }
    pub async fn refresh(&mut self) -> Result<()> {
        self.lease.refresh().await?;
        if !self.published {
            self.publish_queue().await?;
        }
        Ok(())
    }

    async fn confirm(&self) -> Result<()> {
        let name = self.lease.name();
        let held = lock_get(self.hub.as_ref(), name).await?.as_ref() == Some(self.lease.record())
            && self
                .hub
                .doc_get(name)
                .await?
                .is_some_and(|d| d.revision == self.lease.revision());
        if !held {
            return Err(LeaseError::LeaseLost { name: name.into() }.into());
        }
        Ok(())
    }

    // Read the public revision *before* confirming the private lease. A
    // takeover always replaces that revision, even if the view is unchanged,
    // so a delayed update from the former holder cannot undo it.
    async fn publish_queue(&mut self) -> Result<()> {
        let key = queue::public_key(&self.repo)?;
        let previous = self.hub.doc_get(&key).await?;
        self.confirm().await?;
        if self.lease.value() == &json!({}) {
            // Even an empty view after a drop has spent request IDs.
            // Never recreate the journal from a public view.
            ensure!(previous.is_none(), "public queue without dispatch history");
        } else if let Some(doc) = previous {
            let view = self.kept.queue.document();
            self.hub.doc_update(&key, view, doc.revision).await?;
        } else {
            self.hub
                .doc_create(&key, self.kept.queue.document())
                .await?;
        }
        self.published = true;
        Ok(())
    }

    /// The entry that took this very request, even if it has left since.
    pub async fn taken(&self, msg: &Message) -> Result<Option<String>> {
        let id = &msg.env.id;
        let queue = self.queue();
        if queue.holds(id) {
            let entry = queue.entry_of(id).filter(|_| queue.accepted(msg));
            return Ok(entry.map(str::to_owned));
        }
        let spent = self.spent(id).await?;
        Ok(spent.and_then(|s| s.entry_of(msg)))
    }

    async fn spent(&self, id: &str) -> Result<Option<Spent>> {
        let key = queue::spent_key(&self.repo, id)?;
        let doc = self.hub.doc_get(&key).await?;
        let spent = doc.map(|d| serde_json::from_value(d.value));
        spent.transpose().context("invalid spent Land request")
    }

    /// What is kept beside the queue of this ask and of its pull request.
    async fn past(&self, msg: &Message) -> Result<Past> {
        let mut past = Past::default();
        // Without a pull request it is refused.
        let Some(pr) = msg.env.about.as_ref().and_then(|a| a.pr) else {
            return Ok(past);
        };
        if !self.queue().holds(&msg.env.id) {
            past.spent = self.spent(&msg.env.id).await?;
        }
        let key = queue::newest_key(&self.repo, pr)?;
        let doc = self.hub.doc_get(&key).await?;
        let newest = doc.map(|d| serde_json::from_value(d.value));
        let place = queue::place_key(&self.repo, msg.place.seq)?;
        if let Some(doc) = self.hub.doc_get(&place).await? {
            let id = doc.value["request"].as_str();
            past.place = Some(id.context("invalid spent REQ place")?.into());
        }
        past.newest = newest.transpose().context("invalid newest Land request")?;
        Ok(past)
    }

    /// Give each spent request a document of its own before the queue lets it
    /// go. Each was taken for good, so this also holds if the save after it
    /// fails, and a delayed write of a former holder says the same.
    async fn archive(&self, spent: &BTreeMap<String, Accepted>) -> Result<()> {
        let hub = self.hub.as_ref();
        let mut newest = BTreeMap::<u64, Newest>::new();
        for (id, a) in spent {
            let key = queue::spent_key(&self.repo, id)?;
            write_once(hub, &key, json!(a.spent(id))).await?;
            let key = queue::place_key(&self.repo, a.seq())?;
            write_once(hub, &key, json!({"request": id})).await?;
            let pr = a.pr().context("missing PR")?;
            if newest.get(&pr).is_none_or(|n| n.seq < a.seq()) {
                newest.insert(pr, a.newest(id));
            }
        }
        for (pr, new) in newest {
            let key = queue::newest_key(&self.repo, pr)?;
            let Some(old) = hub.doc_get(&key).await? else {
                hub.doc_create(&key, json!(new)).await?;
                continue;
            };
            let known: Newest =
                serde_json::from_value(old.value).context("invalid newest Land request")?;
            if known.seq < new.seq {
                hub.doc_update(&key, json!(new), old.revision).await?;
            }
        }
        Ok(())
    }

    /// The same for a fence. A later drop of the head can have replaced it.
    async fn archive_fence(&self, fence: &Fence) -> Result<()> {
        let hub = self.hub.as_ref();
        let key = fence.key(&self.repo)?;
        let Some(old) = hub.doc_get(&key).await? else {
            hub.doc_create(&key, json!(fence)).await?;
            return Ok(());
        };
        let known: Fence = serde_json::from_value(old.value).context("invalid fence")?;
        // The places of two EVTs do not compare. The one made later is newer.
        if (known.made, known.after) < (fence.made, fence.after) {
            hub.doc_update(&key, json!(fence), old.revision).await?;
        }
        Ok(())
    }

    /// A landing ends the fences of its pull request.
    async fn end_fences(&self, pr: u64) -> Result<()> {
        for key in self.hub.doc_keys(&fences_key(&self.repo, pr)?).await? {
            if let Some(doc) = self.hub.doc_get(&key).await? {
                self.hub.doc_delete(&key, doc.revision).await?;
            }
        }
        Ok(())
    }

    async fn save(&mut self, mut kept: Kept) -> Result<()> {
        Self::check_front(&kept.queue, kept.attempt.as_ref())?;
        let spent = kept.queue.compact(&self.kept.queue, MOVED);
        self.archive(&spent).await?;
        // Only those that a save has made hold already.
        let saved = |f: &&Fence| self.kept.fences.contains(f);
        let old: Vec<_> = kept
            .fences
            .iter()
            .filter(saved)
            .take(MOVED)
            .cloned()
            .collect();
        for fence in &old {
            self.archive_fence(fence).await?;
        }
        kept.fences.retain(|f| !old.contains(f));
        let mut value = serde_json::to_value(&kept.queue)?;
        value["attempt"] = json!(kept.attempt);
        if let Some(dropped) = &kept.dropped {
            value["dropped"] = json!(dropped);
        }
        if !kept.fences.is_empty() {
            value["fences"] = json!(kept.fences);
        }
        if let Some(refusal) = &kept.refusal {
            value["refusal"] = json!(refusal);
        }
        if !kept.counted.is_empty() {
            value["counted"] = json!(kept.counted);
        }
        let token = self.lease.revision();
        fenced_write(&mut self.lease, token, value).await?;
        self.kept = kept;
        self.published = false;
        self.publish_queue().await
    }

    pub async fn enqueue(&mut self, msg: &Message, intake: Time) -> Result<()> {
        let past = self.past(msg).await?;
        let mut kept = self.kept.clone();
        kept.queue.apply_after(msg, intake, past)?;
        if kept.queue == self.kept.queue {
            // A replay can owe the public write after the fenced save.
            // Never renew the entry or extend the lease here.
            return if self.published {
                self.confirm().await
            } else {
                self.publish_queue().await
            };
        }
        if let Some(r) = &kept.refusal {
            let open = kept.queue.refusable(&r.ask);
            open.context(NotNow("the refusal of the earlier ask is not stated yet"))?;
        }
        self.save(kept).await
    }

    pub async fn withdraw(&mut self, item: &Value) -> Result<Withdrawal> {
        let mut kept = self.kept.clone();
        let action = kept.queue.withdraw(item)?;
        self.save(kept).await?;
        Ok(action)
    }

    /// [Self::withdraw] for the override `by`, whose answer is saved with it.
    /// `None`: there is no such entry. After an error the drop may be saved.
    /// Ask again under a new lease: that fences a write still on its way.
    /// `tail`: EVT as it was before this drop.
    pub async fn drop_ask(
        &mut self,
        by: &str,
        item: &Value,
        tail: &hub::StreamState,
    ) -> Result<Option<(LandAsk, Withdrawal)>> {
        if let Some(done) = self.kept.dropped.clone().filter(|d| d.by == by) {
            let action = match self.queue().asks().contains(&done.ask) {
                true => Withdrawal::Reconcile,
                false => Withdrawal::Removed,
            };
            return Ok(Some((done.ask, action)));
        }
        let ask = self.queue().asks().iter().find(|a| a.matches_item(item));
        let Some(ask) = ask.filter(|a| self.refusing() != Some(*a)).cloned() else {
            return Ok(None);
        };
        let mut kept = self.kept.clone();
        let action = kept.queue.withdraw(item)?;
        kept.dropped = Some(Dropped {
            by: by.into(),
            ask: ask.clone(),
            aside: None,
        });
        kept.fence(&ask, tail);
        self.save(kept).await?;
        Ok(Some((ask, action)))
    }

    /// `why` the last attempt holds up the others, with the operator's way past
    /// it (#4297). `now`: the forge's identity.
    pub fn stuck(&self, why: &anyhow::Error, now: &str) -> Stuck {
        let why = format!("{why:#}");
        let Some(r) = self.record() else {
            return Stuck(why);
        };
        // A status line is cut at its end, and the command has to fit.
        let why: String = why.chars().take(100).collect();
        let a = &r.ask;
        Stuck(format!(
            "{why}. If the forge is no copy, set it aside: hgl-ai land override drop {}#{} {} \
             --at {} --ask-id {} --attempt {} --was {} --receiver {now} --reason TEXT",
            a.repo, a.pr, a.head, a.revision, a.request, r.nonce, r.primary
        ))
    }

    /// Set the last attempt aside for the override `by`, so that it holds up no
    /// other. Its own ask leaves the queue. The operator vouches that the forge is
    /// no copy, and for an attempt that is not over also says what became of it.
    /// The answer has that ask, and what was set aside.
    pub async fn set_aside(
        &mut self,
        by: &str,
        item: &Value,
        tail: &hub::StreamState,
        remote: &Remotes,
        named: &Aside,
    ) -> Result<(LandAsk, Value)> {
        if let Some(done) = self.kept.dropped.clone().filter(|d| d.by == by) {
            let set_aside = done.aside.context("that override set no attempt aside")?;
            return Ok((done.ask, set_aside));
        }
        let mut record = self
            .record()
            .filter(|r| {
                r.nonce == named.attempt && r.primary == named.was && r.ask.matches_item(item)
            })
            .context("the last attempt is not the one that was named")?
            .clone();
        ensure!(
            remote.identity().await? == named.receiver,
            "the forge does not have that receiver now"
        );
        let open = record.outstanding();
        ensure!(
            open || named.outcome.is_none(),
            "that attempt is over, so it takes no outcome"
        );
        // Before main is read: no push of it can land after this.
        let mark = match named.outcome {
            Some(_) => Some(remote.advance_mark().await?),
            None => None,
        };
        let main = match remote.on_primary(&record.staged).await {
            Ok(true) => "main holds",
            Ok(false) => "main does not hold",
            Err(_) => "it is not known whether main holds",
        };
        ensure!(
            !open || named.outcome.is_some(),
            "{main} the landing of that attempt. Say which is right: run it again with \
             --outcome landed or --outcome missed"
        );
        let set_aside = json!({
            "attempt":record.nonce,
            "was":record.primary,
            "receiver":named.receiver,
            "merge":record.staged.merge,
            "state":record.state,
            "main":main,
            "outcome":named.outcome.map(Said::word)
        });
        self.refresh().await?;
        let ask = record.ask.clone();
        let mut kept = self.kept.clone();
        kept.attempt = None;
        let first = self.count_first;
        // An override has no entry in the queue, and is not counted.
        let by_rules = record.by_rules();
        match (named.outcome, mark) {
            (Some(Said::Landed), Some(mark)) => {
                ensure!(
                    main == "main holds",
                    "{main} that landing, so it cannot be stated"
                );
                if by_rules {
                    kept.queue.withdraw(item)?;
                    kept.counted.add(&record.nonce, Fate::Landed, first);
                    kept.fence(&ask, tail);
                }
                // What is left is to state it, as after any landing.
                (record.primary, record.mark) = (named.receiver.clone(), mark);
                record.state = State::Landed;
                kept.attempt = Some(record);
            }
            (Some(_), _) if !by_rules => {
                // It is spent, so the kit's next run of it does not push again.
                let why = "an operator set its attempt aside as missed";
                let ended = json!(Merged::Refused(why.into()));
                write_once(self.hub.as_ref(), &merged_key(&ask.request)?, ended).await?;
            }
            (Some(_), _) => {
                kept.queue.withdraw(item)?;
                kept.queue.settle(&ask, false)?;
                kept.counted.add(&record.nonce, Fate::Unknown, first);
                kept.fence(&ask, tail);
            }
            // It missed, and its ask waits for another attempt.
            (None, _) => {
                let asks = self.queue().asks().iter();
                let mut left = asks.filter(|a| self.refusing() != Some(*a));
                if let Some(left) = left.find(|a| a.request == ask.request) {
                    kept.queue.refuse(left)?;
                    kept.fence(&ask, tail);
                }
            }
        }
        kept.dropped = Some(Dropped {
            by: by.into(),
            ask: ask.clone(),
            aside: Some(set_aside.clone()),
        });
        self.save(kept).await?;
        Ok((ask, set_aside))
    }

    /// The place of the newest drop for this task at this head, in the EVT made
    /// at `made`. All of that one is later than a drop from before it.
    pub async fn dropped_at(
        &self,
        pr: u64,
        task: u64,
        head: &str,
        made: Time,
    ) -> Result<Option<u64>> {
        let after = |f: &Fence| match f.made {
            Some(of) if of != made => 0,
            _ => f.after,
        };
        let mut fences = self.kept.fences.iter();
        let fence = fences.find(|f| (f.pr, f.task, &*f.head) == (pr, task, head));
        if let Some(fence) = fence {
            return Ok(Some(after(fence)));
        }
        let key = format!("{}{task}.{head}", fences_key(&self.repo, pr)?);
        let Some(doc) = self.hub.doc_get(&key).await? else {
            return Ok(None);
        };
        let fence: Fence = serde_json::from_value(doc.value).context("invalid fence")?;
        Ok(Some(after(&fence)))
    }

    /// End an ask. The decision is saved first, so after an interruption the
    /// same refusal is stated, whatever would be judged by then.
    pub async fn refuse(&mut self, ask: &LandAsk, body: Value) -> Result<()> {
        self.state_refusal().await?;
        self.refresh().await?;
        self.queue().refusable(ask)?;
        let mut kept = self.kept.clone();
        kept.refusal = Some(Refusal {
            ask: ask.clone(),
            body,
        });
        self.save(kept).await?;
        self.state_refusal().await
    }

    /// State the saved refusal, then let its entry go.
    pub async fn state_refusal(&mut self) -> Result<()> {
        let Some(refusal) = self.kept.refusal.clone() else {
            return Ok(());
        };
        let event = Draft::new("evt.lander.refused", refusal.body)
            .id(crate::standing::refused_id(&refusal.ask.request))
            .about(refusal.ask.about());
        state_once(self.hub.as_ref(), event).await?;
        let mut kept = self.kept.clone();
        kept.queue.refuse(&refusal.ask)?;
        kept.refusal = None;
        self.save(kept).await
    }

    /// Re-read the retained policy under the lease. Save the exact review,
    /// task, gate and one-use Git mark before the only push of this attempt.
    /// On any ambiguous result the next action is recovery, never a resend.
    /// `read`: how far EVT was read, after the last call of `current_evt`.
    pub async fn dispatch(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_>,
        current_evt: impl AsyncFn() -> Result<u64>,
        read: impl Fn() -> u64,
    ) -> Result<()> {
        self.sent = Sent::No;
        // Before any write. The receiver that answered for the change takes it.
        let primary = remote.identity().await?;
        if let Ok(asked) = gate.asked {
            ensure!(asked.receiver == primary, OTHER_PRIMARY);
        }
        self.clear_of_last(remote, &primary).await?;
        self.refresh().await?;
        let mut kept = self.kept.clone();
        let ask = kept
            .queue
            .asks()
            .iter()
            .find(|a| a.pr == staged.pr && a.head == staged.head)
            .context("not queued")?
            .clone();
        ensure!(self.refusing() != Some(&ask), "the ask is being refused");
        let active = kept.queue.begin(&ask)?;
        // An override's push has no entry in the queue that would show it.
        ensure!(!self.outstanding(), UNSETTLED);
        // Before anything is saved: without the proof there is no attempt.
        let until = self.lease.record().until;
        let proof = gate.prove(self.hub.as_ref(), &ask, until).await?;
        self.refresh().await?;
        let (decision, _) = gate
            .check(
                self.hub.as_ref(),
                remote,
                &ask,
                &staged,
                &mark,
                &proof,
                &current_evt,
            )
            .await?;
        let asked = gate.asked.map_err(|why| anyhow::anyhow!("{why}"))?;
        let before = decision.before(self.hub.as_ref()).await?;
        self.unspent(&mark, &staged, &primary)?;
        let record = Record {
            ask: active,
            staged,
            primary,
            mark,
            nonce: hub::new_id(),
            review: Some(decision.review.clone()),
            unit: Some(decision.changed()?.clone()),
            proofs: decision.proofs(),
            read: decision.read.clone(),
            overridden: None,
            state: State::Dispatched,
        };
        record.validate(&self.repo)?;
        kept.attempt = Some(record.clone());
        self.save(kept).await?;
        self.refresh().await?;
        let (current, facts) = gate
            .check(
                self.hub.as_ref(),
                remote,
                &record.ask,
                &record.staged,
                &record.mark,
                &proof,
                &current_evt,
            )
            .await?;
        ensure!(current == decision, "landing decision changed");
        remote.ready(&record.staged, &record.mark).await?;
        (gate.held)().await?;
        let hub = self.hub.clone();
        let rules = current
            .before_acceptance(hub.as_ref(), &facts, gate.settings)
            .await?;
        self.refresh().await?;
        crate::tier::require_current(gate.events, gate.passed, current_evt().await?)?;
        // The documents are read last, so a write during the tail read or
        // any earlier read changes a revision here. The receiver compares
        // each place again under its locks.
        current.unchanged(hub.as_ref()).await?;
        let land = Land {
            pr: record.staged.pr,
            base: record.staged.main.clone(),
            head: record.staged.head.clone(),
            visit: asked.visit.clone(),
            by: By::Rules,
            evidence: Some(current.evidence(asked, before, read())),
        };
        let attempt = Attempt::new(&record.primary, &record.nonce, Some(land));
        let next = remote.mark(&record.mark, &attempt).await?;
        let holds = (gate.hold_labels)();
        let now = hub.clock().now();
        current.settled(gate.settings, &rules, &record.ask.repo, now, &holds)?;
        // One delivered since the tail read is known, though the documents do
        // not show it yet.
        ensure!(!(gate.news)(), "news of the change during the last checks");
        // After the blocking settings read and immediately before the push.
        // A former holder stops here even before a successor advances the mark.
        self.require_held()?;
        self.submit(remote, &record, &next).await
    }

    /// The last attempt leaves room for a new one. One that is over binds none to
    /// its identity, which `renew` replaces (#4297). A backup need not have its
    /// mark then.
    async fn clear_of_last(&self, remote: &Remotes, primary: &str) -> Result<()> {
        if let Some(old) = &self.kept.attempt {
            let bound = match old.primary == primary {
                true => remote.bound(&old.mark).await.map(drop),
                false if old.outstanding() => Err(anyhow::anyhow!(OTHER_PRIMARY)),
                false => Ok(()),
            };
            bound.map_err(|e| self.stuck(&e, primary))?;
        }
        Ok(())
    }

    fn unspent(&self, mark: &str, staged: &Staged, primary: &str) -> Result<()> {
        if let Some(old) = &self.kept.attempt {
            let landed = old.state == State::Finished && old.staged.merge == staged.merge;
            let why = match (old.mark == mark, landed) {
                (true, _) => Some("spent mark"),
                (_, true) => Some("already landed"),
                _ => None,
            };
            if let Some(why) = why {
                return Err(self.stuck(&anyhow::anyhow!(why), primary).into());
            }
        }
        Ok(())
    }

    /// How this `override merge` ended, if it has.
    pub async fn merged(&self, request: &str) -> Result<Option<Merged>> {
        Self::merge_ended(self.hub.as_ref(), request).await
    }

    /// The same, read without the lease.
    pub async fn merge_ended(hub: &dyn Hub, request: &str) -> Result<Option<Merged>> {
        let doc = hub.doc_get(&merged_key(request)?).await?;
        let ended = doc.map(|d| serde_json::from_value(d.value));
        ended.transpose().context("invalid end of an override")
    }

    /// Whether this override's push is not settled yet, so that it can have landed.
    pub fn merging(&self, request: &str) -> bool {
        let open = self.record().filter(|r| r.outstanding() && !r.by_rules());
        open.is_some_and(|r| r.ask.request == request)
    }

    /// Spend an override that has not ended and has no push to settle: a later run
    /// of it gives this answer. Without the lease nothing is written: another
    /// lander can be pushing it.
    pub async fn refuse_merge(&mut self, request: &str, why: String) -> Result<()> {
        self.refresh().await?;
        if self.merged(request).await?.is_some() {
            return Ok(());
        }
        let ended = json!(Merged::Refused(why));
        write_once(self.hub.as_ref(), &merged_key(request)?, ended).await
    }

    /// Whether this override has a push to settle, read without the lease.
    pub async fn merge_began(hub: &dyn Hub, repo: &str, request: &str) -> Result<bool> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let doc = hub.doc_get(&name).await?;
        Ok(doc.is_some_and(|d| {
            let attempt = &d.value["attempt"];
            let open = [State::Dispatched, State::Landed].map(|s| json!(s));
            attempt["overridden"]["request"] == request && open.contains(&attempt["state"])
        }))
    }

    /// The one push of an `override merge` (#4327). It rests on no evidence: the
    /// receiver still holds it to this base, head and visit. As for
    /// [Self::dispatch], what follows is recovery, also after an error.
    /// `allowed`: the settings of now, right before the push.
    #[allow(clippy::too_many_arguments)]
    pub async fn merge(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        answer: &Answer,
        ask: LandAsk,
        overridden: Overridden,
        allowed: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.sent = Sent::No;
        let source = answer.source.as_ref();
        let visit = source
            .context("the receiver named no source")?
            .visit
            .clone();
        ensure!(!self.outstanding(), UNSETTLED);
        self.clear_of_last(remote, &answer.receiver).await?;
        self.unspent(&mark, &staged, &answer.receiver)?;
        self.refresh().await?;
        let record = Record {
            ask,
            staged,
            primary: answer.receiver.clone(),
            mark,
            nonce: hub::new_id(),
            unit: None,
            proofs: Vec::new(),
            read: None,
            review: None,
            overridden: Some(overridden),
            state: State::Dispatched,
        };
        record.validate(&self.repo)?;
        let mut kept = self.kept.clone();
        kept.attempt = Some(record.clone());
        self.save(kept).await?;
        remote.ready(&record.staged, &record.mark).await?;
        let land = Land {
            pr: record.staged.pr,
            base: record.staged.main.clone(),
            head: record.staged.head.clone(),
            visit,
            by: By::Override,
            evidence: None,
        };
        let attempt = Attempt::new(&record.primary, &record.nonce, Some(land));
        let next = remote.mark(&record.mark, &attempt).await?;
        self.refresh().await?;
        allowed()?;
        self.require_held()?;
        self.submit(remote, &record, &next).await
    }

    /// The only push of the saved attempt. `next`: the mark that states it.
    async fn submit(&mut self, remote: &Remotes, record: &Record, next: &str) -> Result<()> {
        self.sent = Sent::Yes(None);
        let pushed = remote.land(&record.staged, &record.mark, next).await?;
        if pushed.taken {
            return Ok(());
        }
        let refusal = match attempt::Refusal::read(&pushed.output, &record.nonce) {
            None if pushed.stale => Some(attempt::Refusal {
                nonce: None,
                reason: "main or the mark moved before the push".into(),
                hub: None,
            }),
            refusal => refusal,
        };
        let why = refusal.as_ref().map(|r| r.reason.clone());
        self.sent = Sent::Yes(refusal);
        match why {
            Some(why) => anyhow::bail!("the forge refused attempt {}: {why}", record.nonce),
            None => anyhow::bail!(
                "the push of attempt {} failed, no reason given",
                record.nonce
            ),
        }
    }

    /// The local deadline, without a read. A takeover still needs the
    /// mark fence for a write already in flight.
    fn require_held(&self) -> Result<()> {
        ensure!(
            self.hub.clock().now() < self.lease.record().until,
            "lost dispatch lease"
        );
        Ok(())
    }

    /// Fence a possibly delayed push before settling the saved attempt.
    /// A landed entry remains active until its original decision is published.
    pub async fn recover(&mut self, remote: &Remotes) -> Result<Option<&Record>> {
        // Another primary, even a copy holding the saved mark and old
        // main, cannot establish a miss. Leave the journal untouched.
        if let Some(record) = self.record().filter(|r| r.outstanding()) {
            remote.require(&record.primary).await?;
        }
        self.refresh().await?;
        let Some(mut record) = self.kept.attempt.clone() else {
            return Ok(None);
        };
        match record.state {
            State::Dispatched => {
                let (_, landed) = remote
                    .resume(&record.staged, &record.mark, &record.primary)
                    .await?;
                let mut kept = self.kept.clone();
                let outcome = match (landed, &self.sent) {
                    (true, _) => Some(Fate::Landed),
                    (false, Sent::No) => None,
                    (false, Sent::Lost) => Some(Fate::Unknown),
                    (false, Sent::Yes(refusal)) => Some(refusal.clone().into()),
                };
                // The count is of what the hub does to the rules' evidence.
                if let Some(outcome) = outcome.filter(|_| record.by_rules()) {
                    let first = self.count_first;
                    kept.counted.add(&record.nonce, outcome, first);
                }
                if landed {
                    record.state = State::Landed;
                } else {
                    if record.by_rules() {
                        kept.queue.settle(&record.ask, false)?;
                    }
                    record.state = State::Missed;
                }
                kept.attempt = Some(record);
                self.save(kept).await?;
            }
            State::Landed => {
                remote.bound(&record.mark).await?;
                ensure!(
                    remote.on_primary(&record.staged).await?,
                    "saved landing missing from primary"
                );
                self.refresh().await?;
            }
            State::Missed | State::Finished => return Ok(None),
        }
        Ok(self.record().filter(|r| r.state == State::Landed))
    }

    pub async fn finish(&mut self, remote: &Remotes) -> Result<()> {
        let mut record = self
            .recover(remote)
            .await?
            .context("no landed record to finish")?
            .clone();
        state_once(self.hub.as_ref(), record.landed()?).await?;
        self.end_fences(record.ask.pr).await?;
        let mut kept = self.kept.clone();
        if let Some(o) = &record.overridden {
            let ended = json!(record.merged(o));
            write_once(self.hub.as_ref(), &merged_key(&o.request)?, ended).await?;
            // The entry for the same head has what it asked for.
            let same = |a: &&LandAsk| a.pr == record.ask.pr && a.head == record.ask.head;
            let mut asks = self.queue().asks().iter().filter(same);
            if let Some(ask) = asks.find(|a| self.refusing() != Some(*a)) {
                kept.queue.refuse(ask)?;
            }
        } else {
            kept.queue.settle(&record.ask, true)?;
        }
        kept.fences.retain(|f| f.pr != record.ask.pr);
        record.state = State::Finished;
        kept.attempt = Some(record);
        self.save(kept).await
    }

    /// After [Self::finish], also where only the public view is still owed. The ref
    /// just takes room on the second host, and a host that hangs can outlast the lease.
    pub async fn unstage(&self, remote: &Remotes) {
        if let Some(Record { staged, .. }) = self.record().filter(|r| r.state == State::Finished)
            && let Err(e) = remote.unstage(staged).await
        {
            tracing::warn!(pr = staged.pr, why = %e, "staged ref not deleted");
        }
    }
}
