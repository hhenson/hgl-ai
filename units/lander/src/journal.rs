//! The service record, private to the lander. One outstanding dispatch per repo.
//! The queue and record share a kit lease. The Git mark fences remote pushes.
use crate::{
    attempt::{self, Attempt, By, Land},
    builds::DispatchPass,
    count::{Counted, Fate},
    landing::{Allowed, Remotes, Staged},
    overrides::{Aside, Outcome as Said, SET_ASIDE},
    past::AskedOn,
    plan::Told,
    queue::{self, Accepted, LandAsk, Newest, NotNow, Past, Queue, Spent, Withdrawal, in_part},
    redact::redact,
    review_judge::{Judgement, Outcome},
    review_policy::{MAX_STAGES, is_id},
    risk::Proof,
    settings::Figures,
    standing::way_past,
    unread::{self, Mended},
};
use anyhow::{Context, Result, ensure};
use futures::{FutureExt, StreamExt, future::BoxFuture};
use hgl_ai_kit::{
    Doc, Draft, Hub, HubError, Lease, LeaseError, LockRecord, Message, Revision, Time,
    fenced_write, hub, lock_acquire, lock_get, lock_take_over,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

/// A green gate's clock belongs to the exact gate. Exclusions outlive
/// replacement and are keyed by immutable queue request, never PR number.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewWait {
    pub since: Option<Time>,
    /// Requested reads agreed on a gap. Ordinary review success cannot clear it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub risk: BTreeMap<String, crate::risk::Persistent>,
    pub excluded: BTreeMap<String, BTreeSet<String>>,
    /// Roots held before testing. Older records contain only the exclusion
    /// map, so keep their original review requirement on replay.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub before_gate: BTreeSet<String>,
}

impl TrainWait {
    pub(crate) fn until(&self, now: Time, limit: u32, unsettled: &BTreeSet<&str>) -> Option<Time> {
        let deadline = self.since + crate::settings::seconds(limit);
        (limit > 0
            && now < deadline
            && unsettled
                .iter()
                .any(|request| self.requests.contains(*request)))
        .then_some(deadline)
    }
}

#[cfg(test)]
mod train_wait_tests {
    use super::*;
    use crate::settings::seconds;
    use hgl_ai_kit::clock::{Clock, ScriptedClock};

    #[test]
    fn the_deadline_releases_the_ready_prefix() {
        let clock = ScriptedClock::at_epoch();
        let wait = TrainWait {
            since: clock.now(),
            requests: BTreeSet::from(["ask-3".into(), "ask-4".into()]),
        };
        let unsettled = BTreeSet::from(["ask-4", "new-ask"]);
        let deadline = clock.now() + seconds(180);
        clock.advance(seconds(179));
        assert_eq!(wait.until(clock.now(), 180, &unsettled), Some(deadline));
        assert_eq!(wait.until(clock.now(), 0, &unsettled), None);
        assert_eq!(wait.until(clock.now(), 179, &unsettled), None);
        assert_eq!(
            wait.until(clock.now(), 180, &BTreeSet::from(["new-ask"])),
            None
        );
        clock.advance(seconds(1));
        assert_eq!(wait.until(clock.now(), 180, &unsettled), None);
    }
}

impl std::fmt::Display for TrainStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} train", self.repo)?;
        for pr in &self.members {
            write!(f, " #{pr}")?;
        }
        write!(f, ", refused attempts: {}", self.refused_attempts)?;
        match &self.held {
            Some(held) => write!(f, ", waits for a person: {held}"),
            None => Ok(()),
        }
    }
}

impl Red {
    /// Go on to this gate. It is a repeat if nobody joined, nobody left and the one before had
    /// `begun`. What a refusal leaves has no gate yet, so its first one is no extra work. One
    /// that waits beside it, as it conflicts with what is left, has not left.
    fn go_on(&mut self, gate: &TrainGate, queue: &Queue, begun: bool) {
        let mut next: BTreeSet<_> = gate.members.iter().map(|m| m.request.clone()).collect();
        let joined = next.iter().any(|new| !self.members.contains(new));
        // Keep prior waiters without treating a later arrival as an old member.
        for ask in queue.asks() {
            if self.members.contains(&ask.request) {
                next.insert(ask.request.clone());
            }
        }
        let left = self.members.difference(&next).next().is_some();
        self.charged = !joined && !left && (self.charged || begun);
        self.members = next;
    }
}

impl Red {
    /// The saved count. An earlier lander also charged the first gate of what a refusal left,
    /// and held it back before it sent anything. So its mark stays only beside sent requests.
    /// It did not say which kept compiles are older than the gate, so they all count as such.
    fn saved(value: &Value, jobs: &TrainJobs, book: &crate::ahead::Book) -> Result<Option<Self>> {
        let mut red: Option<Self> = part(value, "train_red")?;
        let saved = &value["train_red"];
        if let Some(red) = red.as_mut().filter(|_| saved.get("repeat").is_none()) {
            red.charged = saved["charged"] == true && !jobs.is_empty();
            red.older = book.ids();
        }
        Ok(red)
    }
}

impl<'a> Cost<'a> {
    pub(crate) fn of(jobs: &'a TrainJobs, answers: &crate::plan::Asked, charged: bool) -> Self {
        let mut taken = BTreeMap::new();
        for (id, job) in jobs {
            let told = answers.get(id).map(|(_, told)| told);
            if !matches!(told, Some(Told::Late { .. } | Told::Refused { .. })) {
                *taken.entry(job.target()).or_default() += 1;
            }
        }
        Self {
            jobs,
            taken,
            charged,
        }
    }

    /// How many of them were extra.
    pub(crate) fn extra(&self) -> usize {
        let free = usize::from(!self.charged);
        self.taken.values().map(|n| n - free).sum()
    }

    pub(crate) fn saved(&self, job: &Draft) -> bool {
        job.id.as_ref().is_some_and(|id| self.jobs.contains_key(id))
    }

    /// How many more these would be. One that was saved already is counted.
    pub(crate) fn more(&self, requests: &[Draft]) -> usize {
        let new = |job: &&Draft| !self.saved(job);
        let extra = |job: &&Draft| {
            let platform = crate::builds::platform(&job.body);
            let unit = job.body["unit"].as_str().unwrap_or_default();
            self.charged || self.taken.contains_key(&(unit, &*platform))
        };
        requests.iter().filter(new).filter(extra).count()
    }
}

impl Search {
    pub(crate) async fn current(&self, h: &dyn Hub) -> Result<bool> {
        if (self.good == 0) != self.passed.is_empty() {
            return Ok(false);
        }
        for (key, rev) in &self.passed {
            if !h
                .doc_get(key)
                .await?
                .is_some_and(|doc| doc.revision.0 == *rev && doc.value["replaced"].is_null())
            {
                return Ok(false);
            }
        }
        for failure in std::iter::once(&self.failure).chain(&self.siblings) {
            match failure.evidence(h).await {
                Ok(_) => {}
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(_) => return Ok(false),
            }
        }
        Ok(true)
    }
}

impl TrainGate {
    /// The members past `good` and within `bad` that touch this unit, by their places. The
    /// builder gates a unit only at a tip where a member has it as a target. Without units
    /// every member touches the only target.
    pub(crate) fn touching(&self, unit: &str, good: usize, bad: usize) -> Vec<usize> {
        let touches = |i: &usize| {
            !self.unit_train() || self.members[*i].targets.iter().any(|t| t.unit == unit)
        };
        (good..bad.min(self.members.len()))
            .filter(touches)
            .collect()
    }

    /// What it counts when its failure sends a member back without a probe: with one member
    /// there is nobody to search for.
    pub(crate) fn unprobed(&self, charged: bool) -> usize {
        usize::from(self.members.len() == 1 && self.search.is_none() && !charged)
    }

    pub(crate) fn tip(&self) -> &Staged {
        &self.members[self.width() - 1].staged
    }

    pub(crate) fn restart(&mut self) {
        self.search = None;
        self.sent = None;
        self.restart = Some(hub::new_id());
    }

    /// Take over the probe of `old`, which members left, if it is also the next step of this
    /// group: the search goes on where all up to its red tip are here, and where this group is
    /// the probe's own prefix, its work is a part of the whole gate. `current`: the evidence of
    /// that search still holds.
    pub(crate) fn take_probe(
        &mut self,
        old: &TrainGate,
        jobs: &TrainJobs,
        current: bool,
    ) -> Result<bool> {
        let Some(search) = &old.search else {
            return Ok(false);
        };
        let begins = |n: usize| self.members.get(..n) == Some(&old.members[..n]);
        let goes_on = current && begins(search.bad);
        let width = old.width();
        let whole = self.members.len() == width && begins(width) && !jobs.is_empty();
        if self.platforms != old.platforms || !(goes_on || whole) {
            return Ok(false);
        }
        self.search = goes_on.then(|| search.clone());
        self.restart.clone_from(&old.restart);
        self.sent = Some(SentAs {
            request: old.request()?,
            after: old.after(),
        });
        Ok(true)
    }

    /// Whether the jobs of `old` are those of this gate too.
    pub(crate) fn keeps_work_of(&self, old: Option<&TrainGate>) -> Result<bool> {
        let (Some(sent), Some(old)) = (&self.sent, old) else {
            return Ok(false);
        };
        Ok(sent.request == old.request()? && self.tip() == old.tip())
    }

    /// How many members the gate of now has. Any member can be at fault, as checks read the
    /// whole checkout and units read each other. The likely ones are halved first: a probe ends
    /// at the last member of their first half. Where one is left, a probe ends at it and one
    /// right below it.
    pub(crate) fn width(&self) -> usize {
        let Some(search) = &self.search else {
            return self.members.len();
        };
        match self.touching(search.failure.unit(), search.good, search.bad)[..] {
            [] => (search.good + search.bad) / 2,
            [only] if only + 1 == search.bad => only,
            [only] => only + 1,
            ref some => some[some.len() / 2 - 1] + 1,
        }
    }

    pub(crate) fn after(&self) -> u64 {
        if let Some(sent) = &self.sent {
            return sent.after;
        }
        self.members
            .iter()
            .map(|m| m.after)
            .max()
            .expect("nonempty train gate")
    }

    pub(crate) fn moved(&self) -> Option<(Time, u64)> {
        let moved = self
            .members
            .iter()
            .filter_map(|m| m.moved.map(|(at, _)| at))
            .max()?;
        let floor = self
            .members
            .iter()
            .map(|m| m.moved.map_or(m.after, |(_, floor)| floor))
            .max()?;
        Some((moved, floor))
    }

    // The stable request includes *all* visits, merges and platforms.
    pub(crate) fn request(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        if let Some(sent) = &self.sent {
            return Ok(sent.request.clone());
        }
        Ok(format!(
            "train-{:x}",
            Sha256::digest(serde_json::to_vec(self)?)
        ))
    }

    fn read(value: &Value) -> Result<Option<Self>> {
        let Some(gate) = part::<Self>(value, "train_gate")? else {
            return Ok(None);
        };
        let mut seen = BTreeSet::new();
        let sound = !gate.members.is_empty()
            && gate.search.as_ref().is_none_or(|s| {
                s.bad <= gate.members.len()
                    && s.good.saturating_add(1) < s.bad
                    && s.failure.unit.is_some() == gate.unit_train()
                    && !gate.touching(s.failure.unit(), 0, s.bad).is_empty()
            })
            && gate.targets().is_ok()
            && gate.members.iter().all(|m| seen.insert(&m.request))
            && gate
                .members
                .windows(2)
                .all(|w| w[0].staged.merge == w[1].staged.main);
        in_part(
            "train_gate",
            if sound {
                Ok(())
            } else {
                Err(anyhow::anyhow!("invalid train prefix"))
            },
        )?;
        Ok(Some(gate))
    }
}

impl Proved {
    fn of(unit: &str, platform: &str, pass: &DispatchPass, main: Option<String>) -> Self {
        let records = pass.records.iter();
        Self {
            unit: unit.to_owned(),
            platform: platform.to_owned(),
            build: pass.build,
            verdict: pass.verdict,
            main,
            records: records.map(|(key, rev)| (key.clone(), rev.0)).collect(),
        }
    }
}

impl Record {
    /// Check the persisted evidence without rerunning a newer policy.
    fn valid_success(review: &Judgement) -> bool {
        if review.revision.is_none_or(|n| n == 0) {
            return false;
        }
        let (rule, path, stages) = match &review.outcome {
            Outcome::Holds { rule, path, stages } => (rule, path, stages),
            Outcome::Skipped => {
                return review.judged.as_ref().is_some_and(|j| {
                    j["exceptions"]
                        .as_array()
                        .is_some_and(|xs| xs.iter().any(|x| x["proof"] == "reviewed"))
                });
            }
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
        let changed = &self.unit;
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

    fn gate_free(&self) -> bool {
        self.train
            .as_ref()
            .is_some_and(|saved| saved.attempt.v == 5 && !saved.attempt.needs_gate())
    }

    fn repeats_free_decision(&self, prior: &Self) -> bool {
        self.gate_free()
            && prior.gate_free()
            && prior.state == State::Missed
            && self.primary == prior.primary
            && self.review.revision == prior.review.revision
            && self
                .asks()
                .map(|a| (&a.request, &a.head))
                .eq(prior.asks().map(|a| (&a.request, &a.head)))
            && self
                .train
                .as_ref()
                .zip(prior.train.as_ref())
                .is_some_and(|(new, old)| {
                    let (new, old) = (&new.attempt.land, &old.attempt.land);
                    new.base == old.base
                        && new.hold_labels == old.hold_labels
                        && new
                            .members
                            .iter()
                            .zip(&old.members)
                            .all(|(a, b)| a.visit == b.visit && a.audit().ok() == b.audit().ok())
                })
    }

    fn outstanding(&self) -> bool {
        matches!(self.state, State::Dispatched | State::Landed)
    }

    /// Evidence for the rules, or an override in its place.
    fn valid_ground(&self) -> bool {
        match &self.over {
            Some(_) => self.proofs.is_empty() && self.read.is_none(),
            None => self.valid_proofs() && Self::valid_success(&self.review),
        }
    }

    /// See [Journal::stuck].
    fn stuck(&self, why: &str, now: &str) -> Stuck {
        let a = &self.ask;
        let command = format!(
            "hgl-ai land override {SET_ASIDE} {}#{} {} --at {} --ask-id {} --attempt {} --was {} \
             --receiver {now} --reason TEXT",
            a.repo, a.pr, a.head, a.revision, a.request, self.nonce, self.primary
        );
        let then = ". If it stays and the forge is no copy, set it aside: ";
        Stuck(way_past(why, then, &command))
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
        if let Some(train) = &self.train {
            train.validate(self)?;
        }
        if let Some(mark) = &self.scoped {
            self.validate_scoped(mark)?;
        }
        self.events()?;
        Ok(())
    }

    fn validate_scoped(&self, mark: &Attempt) -> Result<()> {
        mark.message()?;
        let (a, s) = (&self.ask, &self.staged);
        ensure!(
            mark.v == 6
                && self.train.is_none()
                && self.over.is_none()
                && mark.receiver == self.primary
                && mark.nonce == self.nonce
                && self.proofs.iter().all(|p| p.main.is_none())
                && mark.land.as_ref().is_some_and(|land| {
                    land.repo.as_ref() == Some(&a.repo)
                        && land.issue == Some(a.task())
                        && land.pr == a.pr
                        && land.base == s.main
                        && land.head == s.head
                }),
            "saved mark differs from its landing record"
        );
        Ok(())
    }
}

mod dispatches;
mod drops;
mod fences;
mod gates;
mod lost;
mod trains;
#[allow(unused_imports)]
pub(crate) use dispatches::PushRefused;
#[allow(unused_imports)]
use dispatches::*;
#[allow(unused_imports)]
pub use dispatches::{Over, Proving, Record};
#[allow(unused_imports)]
pub(crate) use drops::left;
#[allow(unused_imports)]
use drops::*;
#[allow(unused_imports)]
pub use drops::{Ended, UnreadDrop};
#[allow(unused_imports)]
use fences::*;
#[allow(unused_imports)]
pub use gates::GateUnit;
#[allow(unused_imports)]
pub(crate) use gates::SentGate;
#[allow(unused_imports)]
use gates::*;
#[allow(unused_imports)]
use lost::*;
#[allow(unused_imports)]
use trains::*;
#[allow(unused_imports)]
pub(crate) use trains::{Admission, Cost, Red, Search, TrainGate, TrainJob, TrainJobs, TrainWait};
#[allow(unused_imports)]
pub use trains::{Held, TrainStatus};
mod gate;
#[cfg(test)]
pub(crate) use gate::unmet_tier;
mod landed;
mod renew;
mod train;
pub use gate::{Asked, Gate, Work, Works};
pub(crate) use gate::{Survey, current_visit, platforms, require_no_wait, require_unheld};
pub(crate) use landed::landed_id;
pub(crate) use renew::{NotRenewed, Renewal, Renewed};
use train::SavedTrain;
pub(crate) use train::{MemberCheck, TrainWork, publication_key, train_key};

const OTHER_PRIMARY: &str = "attempt is not bound to this primary";
const UNSETTLED: &str = "an earlier attempt is not settled";

impl Dropped {
    fn key(repo: &str, by: &str) -> Result<String> {
        ensure!(hub::is_id(by), "invalid override id");
        Ok(format!("doc.lander.dropped.{}.{by}", queue::token(repo)?))
    }

    /// Whether it is what the override `by` dropped, of a whole ask. One that is not says of no
    /// ask that it was dropped.
    fn is_of(&self, repo: &str, by: &str) -> bool {
        let ask = &self.ask;
        self.by == by
            && hub::is_id(by)
            && ask.repo == repo
            && ask.pr > 0
            && hub::is_id(&ask.request)
            && crate::git::full_head(&ask.head)
    }

    /// Whether it lacks nothing of what a `set-aside` answered.
    fn is_whole(&self) -> bool {
        self.says() != 1
    }

    /// The drop of a whole ask that this is, also where the answer to it does not read.
    fn known(value: &Value, repo: &str, by: &str) -> Option<Self> {
        let drop = Self::deserialize(value).ok();
        drop.filter(|drop| drop.is_of(repo, by))
    }

    /// Whether two records of the override `by` are of two asks, or answer two things. What still
    /// reads of a damaged one counts.
    fn conflict(one: &Value, other: &Value, repo: &str, by: &str) -> bool {
        let known = |value: &Value| Self::known(value, repo, by);
        let two = match (known(one), known(other)) {
            (Some(one), Some(other)) => one.ask != other.ask,
            _ => names_another(&one["ask"], &other["ask"]),
        };
        two || contradicts(&one["aside"], &other["aside"])
    }

    /// The answer of the override `by`: of the records `found` by their names, and of what was
    /// kept beside its document. A `queue-renew` keeps a row there that says something else.
    /// Each is held against each other one, as a record that says more can lack what tells
    /// another apart. Where they do not agree, the override waits. `unread` is one that does
    /// not read.
    async fn settled(
        hub: &dyn Hub,
        repo: &str,
        by: &str,
        mut found: Vec<(String, Value)>,
        mut unread: Option<String>,
    ) -> Result<Self> {
        let key = Self::key(repo, by)?;
        for name in hub.doc_keys(&unread::kept_under(&key)?).await? {
            match hub.doc_get(&name).await {
                Ok(None) => {}
                Ok(Some(doc)) if unread::is_kept(&name, &key, &doc.value) => {
                    found.push((name, doc.value));
                }
                Ok(Some(_)) | Err(HubError::Invalid(_)) => unread = Some(name),
                Err(e) => return Err(e.into()),
            }
        }
        // Only the override itself can have written it.
        found.retain(|(_, value)| value["by"] == by);
        for (i, (name, one)) in found.iter().enumerate() {
            let mut others = found[i + 1..].iter();
            if let Some((other, _)) = others.find(|(_, v)| Self::conflict(one, v, repo, by)) {
                let why = format!("{name} and {other} say two things of what {by} dropped");
                return Err(UnreadDrop(why).into());
            }
        }
        let known = found.iter().find_map(|(_, v)| Self::known(v, repo, by));
        let none = || UnreadDrop(format!("{key} names no ask that {by} dropped"));
        let mut drop = known.ok_or_else(none)?;
        let asides = found.iter().map(|(_, value)| &value["aside"]);
        let most = asides.max_by_key(|aside| says(aside));
        drop.aside = most.filter(|aside| says(aside) > 0).cloned();
        // It can have had the answer, where no other has it.
        if let Some(name) = unread.filter(|_| drop.says() < 2) {
            return Err(UnreadDrop(format!("{name} cannot be read")).into());
        }
        let read = Self::read(&json!(drop), repo, by);
        Ok(read.map_err(|why| UnreadDrop(format!("{key} {why}")))?)
    }

    /// One that has left the dispatch document.
    async fn archived(hub: &dyn Hub, repo: &str, by: &str) -> Result<Option<Self>> {
        let key = Self::key(repo, by)?;
        let doc = match hub.doc_get(&key).await {
            Ok(None) => return Ok(None),
            Ok(Some(doc)) => doc,
            Err(HubError::Invalid(why)) => return Err(UnreadDrop(why).into()),
            Err(e) => return Err(e.into()),
        };
        if Self::known(&doc.value, repo, by).is_some() {
            let found = vec![(key, doc.value)];
            return Ok(Some(Self::settled(hub, repo, by, found, None).await?));
        }
        let read = Self::read(&doc.value, repo, by);
        Ok(Some(
            read.map_err(|why| UnreadDrop(format!("{key} {why}")))?,
        ))
    }

    /// What the document of the override `by` holds, or why that is no drop.
    fn read(value: &Value, repo: &str, by: &str) -> Result<Self, String> {
        match Self::deserialize(value) {
            Ok(done) if done.is_of(repo, by) && done.is_whole() => Ok(done),
            Ok(done) if done.is_of(repo, by) => Err(format!(
                "does not say what became of the attempt that {by} set aside"
            )),
            Ok(_) => Err(format!("names no ask that {by} dropped")),
            Err(e) => Err(format!("cannot be read: {e}")),
        }
    }

    /// What was dropped, and whether its push is still to be settled.
    fn answer(self, queue: &Queue) -> (LandAsk, Withdrawal) {
        let action = match queue.asks().contains(&self.ask) {
            true => Withdrawal::Reconcile,
            false => Withdrawal::Removed,
        };
        (self.ask, action)
    }

    /// What was dropped, and what the kit records as its state after that.
    fn after(self, queue: &Queue) -> (LandAsk, Value) {
        if let Some(aside) = self.aside {
            return (self.ask, aside);
        }
        let (ask, action) = self.answer(queue);
        let after = left(&ask, action);
        (ask, after)
    }
}

impl std::fmt::Display for UnreadDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnreadDrop {}

/// What an override landed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub merge: String,
    pub previous_main: String,
    pub unmet: Vec<Value>,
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

impl Fence {
    fn key(&self, repo: &str) -> Result<String> {
        let under = fences_key(repo, self.pr)?;
        Ok(format!("{under}{}.{}", self.task, self.head))
    }

    /// Which of two fences of a head is newer. The places of two EVTs do not compare: the one
    /// made later is newer. The end of a drop is newer than that drop, and older than the next.
    fn at(&self) -> (Option<Time>, u64, u64, bool) {
        (self.made, self.after, self.over, self.ended)
    }

    fn same(&self, other: &Self) -> bool {
        (self.pr, self.task, &self.head) == (other.pr, other.task, &other.head)
    }
}

/// A refusal decided and not yet known to be stated. It is saved before its
/// event is sent: from then on this ask can only end.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Refusal {
    ask: LandAsk,
    body: Value,
    /// Of a member that a red train sent back: what keeps its visit out from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aside: Option<SetAside>,
}

/// A document that follows from a decision. It is written once that is saved, by whoever holds
/// the journal, and before the refusal is stated.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetAside {
    pub key: String,
    pub row: Value,
}

impl SetAside {
    /// The place in EVT that it was decided at, in the EVT made then.
    fn at(row: &Value) -> Option<(Time, u64)> {
        let made = serde_json::from_value(row["made"].clone()).ok()?;
        Some((made, row["through"].as_u64()?))
    }

    /// The later decision counts. A holder that lost its lease can come late with an earlier
    /// one, which would let the same Ready count twice.
    async fn write(&self, hub: &dyn Hub) -> Result<()> {
        loop {
            let wrote = match hub.doc_get(&self.key).await? {
                Some(old)
                    if old.value == self.row || Self::at(&old.value) >= Self::at(&self.row) =>
                {
                    return Ok(());
                }
                Some(old) => {
                    hub.doc_update(&self.key, self.row.clone(), old.revision)
                        .await
                }
                None => hub.doc_create(&self.key, self.row.clone()).await,
            };
            match wrote {
                Ok(_) => return Ok(()),
                // Somebody else wrote it, so it is another one now.
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl SentGate {
    pub(crate) fn of(ask: &LandAsk, request: &Draft) -> Result<Self> {
        let text = |key: &str| {
            let text = request.body[key].as_str().map(str::to_owned);
            text.with_context(|| format!("a gate request without {key}"))
        };
        Ok(Self {
            build: text("id")?,
            request: request.id.clone().context("missing gate ID")?,
            pr: ask.pr,
            head: ask.head.clone(),
            base: text("base")?,
            life: request.body["life"].as_u64(),
        })
    }

    fn is_sound(&self) -> bool {
        crate::builds::valid_id(&self.build)
            && self.pr > 0
            && self.life != Some(0)
            && [&self.head, &self.base]
                .iter()
                .all(|sha| crate::git::full_head(sha))
    }
}

/// All that one fenced write replaces.
#[derive(Clone)]
struct Kept {
    ahead: crate::ahead::Book,
    queue: Queue,
    attempt: Option<Record>,
    /// Conditional mirror deletions still owed, even after the next attempt.
    unstage: VecDeque<(u64, String)>,
    drops: Vec<Dropped>,
    /// By the request of each override whose answer the kit has not recorded.
    ends: BTreeMap<String, Ended>,
    fences: Vec<Fence>,
    refusal: Option<Refusal>,
    counted: Counted,
    /// The gates of the open asks.
    gates: Vec<AskedOn>,
    /// The gate requests whose builds may not be recorded yet, also of entries that left.
    sent: Vec<SentGate>,
    /// Open requests in the order first admitted to the train. This grants
    /// no standing: every look proves each member again.
    train: Vec<Admission>,
    /// Set before attempting the roster CAS, cleared after its release.
    train_place: bool,
    train_gate: Option<TrainGate>,
    train_jobs: TrainJobs,
    /// Replies are separate from the membership that determines request IDs.
    train_answers: crate::plan::Asked,
    train_red: Option<Red>,
    /// Only to be shown: each look finds it again.
    train_held: Option<Held>,
    train_refusals: u64,
    train_wait: Option<TrainWait>,
    review_wait: ReviewWait,
    /// By the request of each `queue-renew` whose answer the kit has not recorded: what
    /// it set aside.
    renewed: BTreeMap<String, Vec<String>>,
    /// The request of the active entry, where `queue-renew` made its drop pending and no
    /// operator's drop of it is known. If its push missed, its asker is told.
    untold: Option<String>,
}

impl Kept {
    fn empty(repo: &str) -> Result<Self> {
        Ok(Self {
            ahead: Default::default(),
            queue: Queue::new(repo)?,
            attempt: None,
            unstage: VecDeque::new(),
            drops: Vec::new(),
            ends: BTreeMap::new(),
            fences: Vec::new(),
            refusal: None,
            counted: Counted::default(),
            gates: Vec::new(),
            sent: Vec::new(),
            train: Vec::new(),
            train_place: false,
            train_gate: None,
            train_jobs: TrainJobs::new(),
            train_answers: BTreeMap::new(),
            train_red: None,
            train_held: None,
            train_refusals: 0,
            train_wait: None,
            review_wait: ReviewWait::default(),
            renewed: BTreeMap::new(),
            untold: None,
        })
    }

    fn pinned(&self) -> BTreeSet<String> {
        let pinned = self.train_gate.iter().flat_map(|g| &g.members);
        let prefix = self
            .attempt
            .iter()
            .filter(|r| r.outstanding())
            .flat_map(Record::prefix);
        pinned
            .map(|m| m.request.clone())
            .chain(prefix.map(|m| m.ask.request.clone()))
            .collect()
    }

    // Changing the public flag invalidates an operator's old drop even
    // though the private push owner stays the same.
    fn revise_members(&mut self, previous: &Self) -> Result<()> {
        let old = previous.pinned();
        let new = self.pinned();
        for id in old.symmetric_difference(&new) {
            // A queue renewal installs an already versioned recovery plan
            // into an empty journal. It does not admit those members again.
            if !previous.queue.asks().iter().any(|a| a.request == *id) {
                continue;
            }
            let Some(ask) = self.queue.revise_member(id)? else {
                continue;
            };
            if let Some(refusal) = &mut self.refusal
                && refusal.ask.request == *id
            {
                refusal.ask.revision = ask.revision;
            }
            if let Some(record) = self.attempt.as_mut().filter(|r| r.outstanding())
                && let Some(train) = &mut record.train
                && let Some(member) = train.prefix.iter_mut().find(|p| p.ask.request == *id)
            {
                member.ask.revision = ask.revision;
            }
        }
        Ok(())
    }

    fn settle_tip(&mut self, tip: &str, ask: &LandAsk) -> Result<()> {
        self.ahead.landed(tip);
        self.replace_gate(None);
        self.queue.settle(ask, true)?;
        Ok(())
    }

    fn replace_gate(&mut self, gate: Option<TrainGate>) {
        let (_, charged) = self.spent();
        let extra = Cost::of(&self.train_jobs, &self.train_answers, charged).extra();
        if let Some(old) = self.train_gate.clone().filter(|_| extra > 0) {
            self.red(&old).builds += extra;
        }
        let begun = self.begun();
        if let Some(red) = &mut self.train_red {
            match &gate {
                Some(next) => {
                    red.go_on(next, &self.queue, begun);
                    red.older = self.ahead.ids();
                }
                None => red.charged |= begun,
            }
        }
        let moved =
            |red: &mut Red| matches!(&gate, Some(g) if g.members[0].staged.main != red.main);
        self.train_red.take_if(moved);
        if gate.is_some() {
            self.train_wait = None;
        }
        self.review_wait.since = None;
        self.train_gate = gate;
        self.train_held = None;
        self.train_refusals = 0;
        self.train_jobs.clear();
        self.train_answers.clear();
    }

    /// The same work goes on for fewer members, so its cost stays with this gate.
    fn carry_gate(&mut self, gate: TrainGate) {
        let begun = self.begun();
        if let Some(red) = &mut self.train_red {
            red.go_on(&gate, &self.queue, begun);
        }
        self.train_held = None;
        self.review_wait.since = None;
        self.train_gate = Some(gate);
    }

    /// Whether the gate of now was asked for, also as a kept compile of one of its members.
    /// The book can still have compiles from before this gate, which are no work of its own.
    fn begun(&self) -> bool {
        let older = self.train_red.as_ref().map(|red| &red.older);
        let compiled = self.train_gate.as_ref().is_some_and(|gate| {
            let own = self.ahead.prefix(&gate.members).flat_map(|row| &row.jobs);
            own.into_iter()
                .any(|job| older.is_none_or(|older| !older.contains(&job.id)))
        });
        !self.train_jobs.is_empty() || compiled
    }

    /// The extra builds before the gate of now, and whether all of its own are. Those of a
    /// search are, also where an earlier lander saved it without a count.
    fn spent(&self) -> (usize, bool) {
        let searched = self.train_gate.as_ref().is_some_and(|g| g.search.is_some());
        let red = self.train_red.as_ref().map(|red| (red.builds, red.charged));
        let (builds, charged) = red.unwrap_or_default();
        (builds, charged || searched)
    }

    /// The count of this gate's main, begun here if there is none.
    fn red(&mut self, gate: &TrainGate) -> &mut Red {
        self.train_red.get_or_insert_with(|| Red {
            main: gate.members[0].staged.main.clone(),
            builds: 0,
            charged: false,
            // The batch limit and conflicts can leave older asks outside this gate.
            members: gate
                .members
                .iter()
                .map(|m| m.request.clone())
                .chain(self.queue.asks().iter().map(|a| a.request.clone()))
                .collect(),
            older: BTreeSet::new(),
        })
    }

    /// The dispatch document with this in it.
    fn value(&self) -> Result<Value> {
        let mut value = serde_json::to_value(&self.queue)?;
        value["attempt"] = json!(self.attempt);
        if !self.unstage.is_empty() {
            value["unstage"] = json!(self.unstage);
        }
        if !self.drops.is_empty() {
            value["drops"] = json!(self.drops);
        }
        if !self.ends.is_empty() {
            value["ends"] = json!(self.ends);
        }
        if !self.fences.is_empty() {
            value["fences"] = json!(self.fences);
        }
        if let Some(refusal) = &self.refusal {
            value["refusal"] = json!(refusal);
        }
        if !self.counted.is_empty() {
            value["counted"] = json!(self.counted);
        }
        if !self.gates.is_empty() {
            value["gates"] = json!(self.gates);
        }
        if !self.sent.is_empty() {
            value["sent"] = json!(self.sent);
        }
        if self.ahead != Default::default() {
            value["compile_ahead"] = json!(self.ahead);
        }
        if !self.train.is_empty() {
            value["train"] = json!(self.train);
        }
        if self.train_place {
            value["train_place"] = json!(true);
        }
        if self.train_refusals > 0 {
            value["train_refusals"] = json!(self.train_refusals);
        }
        if let Some(gate) = &self.train_gate {
            value["train_gate"] = json!(gate);
            value["train_jobs"] = json!(self.train_jobs);
            // The send fence survives damage to either queue field. Never
            // release the ahead ref on the strength of an empty default.
            if !self.train_jobs.is_empty() {
                value["train_sent"] = json!({"train_gate":gate, "train_jobs":self.train_jobs});
            }
            if !self.train_answers.is_empty() {
                value["train_answers"] = json!(self.train_answers);
            }
            if let Some(held) = &self.train_held {
                value["train_held"] = json!(held);
            }
        }
        if let Some(red) = &self.train_red {
            value["train_red"] = json!(red);
        }
        if self.review_wait != ReviewWait::default() {
            value["review_wait"] = json!(self.review_wait);
        }
        if let Some(wait) = &self.train_wait {
            value["train_wait"] = json!(wait);
        }
        if !self.renewed.is_empty() {
            value["renewed"] = json!(self.renewed);
        }
        if let Some(untold) = &self.untold {
            value["untold"] = json!(untold);
        }
        Ok(value)
    }

    /// What this override dropped. An older drop has a document of its own,
    /// written before it left this one. Where the row has no answer of a `set-aside`, that
    /// document can have it, or a value that was kept beside that. Where one of these is of
    /// another ask, it is not known which is right.
    async fn dropped(&self, hub: &dyn Hub, repo: &str, by: &str) -> Result<Option<Dropped>> {
        let Some(row) = self.drops.iter().find(|d| d.by == by) else {
            return Dropped::archived(hub, repo, by).await;
        };
        let key = Dropped::key(repo, by)?;
        let mut found = vec![("the row in the dispatch document".to_owned(), json!(row))];
        let mut unread = None;
        match hub.doc_get(&key).await {
            Ok(None) => {}
            Ok(Some(old)) => found.push((key, old.value)),
            Err(HubError::Invalid(_)) => unread = Some(key),
            Err(e) => return Err(e.into()),
        }
        let drop = Dropped::settled(hub, repo, by, found, unread).await?;
        Ok(Some(drop))
    }
}

/// What the saved state says of an ask whose save may have been lost.
pub enum Saved {
    /// The save can still arrive.
    Unknown,
    No,
    /// The queue, and the entry that took the ask, even if it has left since.
    Taken(Box<Queue>, String),
}

impl Kept {
    /// Only an earlier drop of the same head is replaced: this one can be
    /// a stale head, and the branch still at another dropped one (#3468).
    /// `over`: the revision that this is saved over.
    fn fence(&mut self, ask: &LandAsk, tail: &hub::StreamState, over: Revision) {
        let fence = Fence {
            pr: ask.pr,
            task: ask.task(),
            head: ask.head.clone(),
            after: tail.last,
            made: Some(tail.created),
            over: over.0,
            ended: false,
        };
        self.fences.retain(|f| !f.same(&fence));
        self.fences.push(fence);
    }
}

impl std::fmt::Display for PushRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PushRefused {}

impl Proving {
    pub async fn wait<M: std::borrow::Borrow<Message>>(&self, gate: &Gate<'_, M>) -> Result<Proof> {
        gate.prove(self.hub.as_ref(), &self.ask, self.until, false)
            .await
    }

    pub(crate) async fn train<M: std::borrow::Borrow<Message>>(
        &self,
        gate: &Gate<'_, M>,
    ) -> Result<Proof> {
        gate.prove(self.hub.as_ref(), &self.ask, self.until, true)
            .await
    }
}

/// Result of [Journal::write_judgement]: the judgement document's current `serial` and hub
/// `revision`, and whether a new revision was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JudgementWrite {
    pub serial: u64,
    pub revision: Revision,
    pub changed: bool,
}

fn told_value(written: JudgementWrite) -> Value {
    json!({
        "revision": written.revision.0,
        "serial": written.serial,
    })
}

fn parse_told(value: &Value) -> Option<(Revision, u64)> {
    let rev = value.get("revision").and_then(Value::as_u64)?;
    let serial = value.get("serial").and_then(Value::as_u64)?;
    (rev >= 1 && serial >= 1).then_some((Revision(rev), serial))
}

/// The active entry, a pending withdrawal and the attempt share the same
/// lease revision. A takeover fences even a delayed write from an old holder.
pub struct Journal {
    hub: Arc<dyn Hub>,
    lease: Lease,
    ttl: chrono::Duration,
    repo: String,
    kept: Kept,
    published: bool,
    sent: Sent,
    count_first: u32,
    reason_chars: usize,
    /// Whether the refusal of a lost ask can be owed: see [Journal::state_owed].
    owes: bool,
    compact_batch: usize,
    /// Which documents beside the queue were rebuilt.
    mended: Arc<Mended>,
    /// Judgement revisions known to have had `evt.lander.status` published.
    told: std::sync::Mutex<BTreeMap<u64, (Revision, u64)>>,
}

/// Why the dispatch document cannot be read, at this revision of it.
#[derive(Debug)]
pub struct Unread {
    name: String,
    pub at: u64,
    why: String,
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { name, at, why } = self;
        write!(f, "{name} at revision {at} cannot be read: {why}")
    }
}

impl std::error::Error for Unread {}

/// The document without its lease, which the kit keeps in a field of it, and the lease.
fn split(mut doc: Doc) -> (Doc, Result<Option<LockRecord>>) {
    let lease = doc.value.as_object_mut().and_then(|v| v.remove("_lease"));
    let lease = lease.map(serde_json::from_value::<LockRecord>).transpose();
    (doc, in_part("_lease", lease.map_err(Into::into)))
}

/// A field of a saved document, if it has it.
fn part<T: DeserializeOwned>(value: &Value, name: &str) -> Result<Option<T>> {
    let read = value.get(name).map(T::deserialize).transpose();
    in_part(name, read.map_err(Into::into))
}

/// [lock_acquire], also where this holder still has the lease: it could not let go of it, or
/// the answer to its write was lost. The new lease fences what is still on its way. A holder is
/// one run of the lander, which has one journal of a repository at a time, so no other use of
/// that lease is left (hgl-ai#5255).
async fn take_lease(
    hub: Arc<dyn Hub>,
    name: &str,
    holder: &str,
    ttl: chrono::Duration,
) -> Result<Lease> {
    let held = match lock_acquire(hub.clone(), name, holder, ttl).await {
        Err(e @ LeaseError::Held { .. }) => e,
        done => return Ok(done?),
    };
    match lock_get(hub.as_ref(), name).await? {
        Some(own) if own.holder == holder => {
            Ok(lock_take_over(hub, name, holder, ttl, &own).await?)
        }
        _ => Err(held.into()),
    }
}

impl Journal {
    /// Take the lease. `holder` has no other journal of `repo` in use. A document that cannot
    /// be read is left as it is, at its revision (hgl-ai#4371): the error names both, and the
    /// part at fault.
    pub async fn acquire(
        hub: Arc<dyn Hub>,
        repo: &str,
        holder: &str,
        ttl: chrono::Duration,
    ) -> Result<Self> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        Self::readable(hub.as_ref(), &name, repo).await?;
        let lease = take_lease(hub.clone(), &name, holder, ttl).await?;
        let kept = match Self::restore(repo, lease.value()) {
            Ok(kept) => kept,
            // Written since it was read.
            Err(err) => {
                lease.release().await?;
                Self::readable(hub.as_ref(), &name, repo).await?;
                return Err(err);
            }
        };
        let defaults = Figures::default();
        let mut journal = Self {
            hub,
            lease,
            ttl,
            repo: repo.into(),
            kept,
            published: false,
            sent: Sent::Lost,
            count_first: defaults.attempts_counted,
            reason_chars: defaults.attempts_reason_chars,
            compact_batch: defaults.dispatch_compact_batch,
            owes: true,
            mended: Default::default(),
            told: Default::default(),
        };
        let ready = async {
            journal.mend_owed().await?;
            journal.publish_queue().await
        };
        if let Err(err) = ready.await {
            journal.release().await?;
            return Err(err);
        }
        Ok(journal)
    }

    /// Whether the saved document can be read, without its lease.
    async fn readable(hub: &dyn Hub, name: &str, repo: &str) -> Result<()> {
        let Some(doc) = hub.doc_get(name).await? else {
            return Ok(());
        };
        let (doc, lease) = split(doc);
        match lease.and_then(|_| Self::restore(repo, &doc.value)) {
            Ok(_) => Ok(()),
            Err(e) => Err(anyhow::Error::new(Unread {
                name: name.into(),
                at: doc.revision.0,
                why: format!("{e:#}"),
            })),
        }
    }

    /// Whether the repository has a dispatch document. Taking the lease makes one.
    pub(crate) async fn exists(hub: &dyn Hub, repo: &str) -> Result<bool> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        Ok(hub.doc_get(&name).await?.is_some())
    }

    /// When the lease that another holder has now ends.
    pub async fn held_until(hub: &dyn Hub, repo: &str) -> Result<Option<Time>> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        Ok(lock_get(hub, &name).await?.map(|r| r.until))
    }

    /// Ends once no holder has the lease, as after a release. Where the document cannot be
    /// watched it never ends: the caller also waits for the lease's own end.
    pub(crate) async fn given_back(hub: &dyn Hub, repo: &str) {
        let watched = async {
            let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
            // The initial document also catches a lease that is already free.
            let mut writes = hub.doc_watch(&name).await?;
            while let Some(doc) = writes.next().await {
                doc?;
                // Read again: a later write can have the lease once more.
                if lock_get(hub, &name).await?.is_none() {
                    return Ok(());
                }
            }
            anyhow::bail!("the watch of {name} ended")
        };
        let watched: Result<()> = watched.await;
        if let Err(e) = watched {
            let why = redact(&format!("{e:#}"));
            tracing::warn!(repo, %why, "a release of the lease is not seen");
            std::future::pending().await
        }
    }

    /// The revision that the last write was sent at, also of one that failed.
    pub fn revision(&self) -> Revision {
        self.lease.revision()
    }

    /// Whether this very request is saved, read without the lease. `sent`: the
    /// revision that its last write was sent at, 0 if there was none.
    pub async fn saved(hub: &dyn Hub, repo: &str, sent: Revision, msg: &Message) -> Result<Saved> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let queue = match hub.doc_get(&name).await? {
            Some(doc) if doc.revision <= sent => return Ok(Saved::Unknown),
            Some(doc) if doc.value.get("asks").is_some() => Queue::restore(repo, &doc.value)?,
            Some(_) => Queue::new(repo)?,
            None => {
                ensure!(sent == Revision(0), "lost dispatch state");
                Queue::new(repo)?
            }
        };
        // Read after the queue: a request is written there before it leaves.
        let entry = Self::entry(hub, repo, &queue, msg).await?;
        Ok(match entry {
            Some(entry) => Saved::Taken(Box::new(queue), entry),
            None => Saved::No,
        })
    }

    fn restore(repo: &str, value: &Value) -> Result<Kept> {
        if value == &json!({}) {
            return Kept::empty(repo);
        }
        let queue = Queue::restore(repo, value)?;
        let (train_gate, train_jobs) = train::ownership(value)?;
        let train_answers: crate::plan::Asked = part(value, "train_answers")?.unwrap_or_default();
        train::check_answers(train_gate.as_ref(), &train_jobs, &train_answers)?;
        let attempt = in_part(
            "attempt",
            Self::saved_attempt(repo, value, &queue, train_gate.as_ref()),
        )?;
        let refusal = part::<Option<Refusal>>(value, "refusal")?.flatten();
        if let Some(r) = &refusal {
            in_part("refusal", queue.refusable(&r.ask))?;
        }
        let ahead = part(value, "compile_ahead")?.unwrap_or_default();
        let train_red = Red::saved(value, &train_jobs, &ahead)?;
        let drops = match part(value, "drops")? {
            Some(drops) => drops,
            // Saved when only the last one was kept.
            None => part::<Option<Dropped>>(value, "dropped")?
                .flatten()
                .into_iter()
                .collect(),
        };
        let sent: Vec<SentGate> = part(value, "sent")?.unwrap_or_default();
        let sound = match sent.iter().all(SentGate::is_sound) {
            true => Ok(()),
            false => Err(anyhow::anyhow!("a row is not valid")),
        };
        in_part("sent", sound)?;
        let untold: Option<String> = part(value, "untold")?;
        let pending = queue.dropping().map(|ask| &ask.request);
        let named = match untold.is_none() || untold.as_ref() == pending {
            true => Ok(()),
            false => Err(anyhow::anyhow!("no drop of it is pending")),
        };
        in_part("untold", named)?;
        Ok(Kept {
            ahead,
            queue,
            attempt,
            unstage: part(value, "unstage")?.unwrap_or_default(),
            drops,
            ends: part(value, "ends")?.unwrap_or_default(),
            fences: part(value, "fences")?.unwrap_or_default(),
            refusal,
            counted: part(value, "counted")?.unwrap_or_default(),
            gates: part(value, "gates")?.unwrap_or_default(),
            sent,
            train: part(value, "train")?.unwrap_or_default(),
            // Damage can drop the mark alone. The gate still owns its place.
            train_place: part(value, "train_place")?.unwrap_or(false) || train_gate.is_some(),
            train_gate,
            train_jobs,
            train_answers,
            train_red,
            train_held: part(value, "train_held").unwrap_or_default(),
            train_refusals: part(value, "train_refusals")?.unwrap_or_default(),
            train_wait: part(value, "train_wait")?,
            review_wait: part(value, "review_wait")?.unwrap_or_default(),
            renewed: part(value, "renewed")?.unwrap_or_default(),
            untold,
        })
    }

    fn saved_attempt(
        repo: &str,
        value: &Value,
        queue: &Queue,
        gate: Option<&TrainGate>,
    ) -> Result<Option<Record>> {
        let raw = value.get("attempt").context("missing dispatch state")?;
        let attempt: Option<Record> = serde_json::from_value(raw.clone())?;
        ensure!(
            serde_json::to_value(&attempt)? == *raw,
            "invalid journal shape"
        );
        if let Some(record) = &attempt {
            record.validate(repo)?;
            record.check_train_gate(gate)?;
        }
        Self::check_front(queue, attempt.as_ref())?;
        Ok(attempt)
    }

    fn check_front(queue: &Queue, attempt: Option<&Record>) -> Result<()> {
        let active = queue.active();
        // An override has no entry.
        let queued = attempt.filter(|r| r.outstanding() && r.over.is_none());
        let expected = queued.map(|r| &r.ask);
        ensure!(active == expected, "attempt does not match active entry");
        if let Some(record) = queued {
            ensure!(
                record.prefix().all(|p| queue.asks().contains(&p.ask)),
                "train member changed during dispatch"
            );
        }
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
    /// The request of the override whose attempt waits to be settled.
    pub fn overriding(&self) -> Option<&str> {
        let own = |r: &&Record| r.outstanding() && r.over.is_some();
        self.record().filter(own).map(|r| r.ask.request.as_str())
    }
    /// The first attempts, and what became of each.
    pub fn counted(&self) -> &Counted {
        &self.kept.counted
    }
    /// Count this many attempts from now on, each with this much of the forge's reason.
    pub fn count_first(&mut self, attempts: u32, reason_chars: usize) {
        (self.count_first, self.reason_chars) = (attempts, reason_chars);
    }
    /// Move at most this many spent requests, fences and drops, of each, out of the dispatch
    /// document on each save.
    pub fn compact_batch(&mut self, batch: usize) {
        self.compact_batch = batch.max(1);
    }
    /// Where to say from now on which documents were rebuilt.
    pub(crate) fn mended_to(&mut self, mended: Arc<Mended>) {
        self.mended = mended;
    }
    /// Let the lease go. A save whose answer was lost has moved the document past what this
    /// holder knows, with its lease still in force. That one is taken over first, by its own
    /// token, so nobody waits for its end.
    pub async fn release(self) -> Result<bool> {
        let (name, record) = (self.lease.name().to_owned(), self.lease.record().clone());
        if self.lease.release().await? {
            return Ok(true);
        }
        if lock_get(self.hub.as_ref(), &name).await?.as_ref() != Some(&record) {
            return Ok(false);
        }
        let own = lock_take_over(self.hub, &name, &record.holder, self.ttl, &record).await;
        match own {
            Ok(own) => Ok(own.release().await?),
            // Another holder came between.
            Err(LeaseError::Held { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
    /// When the lease ends, unless it is refreshed.
    pub fn until(&self) -> Time {
        self.lease.record().until
    }
    /// Which lease this is. A save can replace the lease by a new one
    /// ([Self::save_if]), and where it ran out before that, a holder can have come between.
    pub(crate) fn lease_token(&self) -> &str {
        &self.lease.record().token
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

    // The private queue has one push owner. Publish the entire pinned train
    // before sending its gate, including members waiting through a probe.
    // A saved stack also owns its prefix until the push is settled.
    fn public_queue(&self) -> Value {
        let members = self.kept.pinned();
        let mut view = self.kept.queue.document();
        for row in view["asks"].as_array_mut().expect("queue entries") {
            if row["request"]
                .as_str()
                .is_some_and(|id| members.contains(id))
            {
                row["under_way"] = json!(true);
            }
        }
        view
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
            let view = self.public_queue();
            self.hub.doc_update(&key, view, doc.revision).await?;
        } else {
            self.hub.doc_create(&key, self.public_queue()).await?;
        }
        self.published = true;
        Ok(())
    }

    /// The entry that took this very request, even if it has left since.
    pub async fn taken(&self, msg: &Message) -> Result<Option<String>> {
        Self::entry(self.hub.as_ref(), &self.repo, self.queue(), msg).await
    }

    async fn entry(
        hub: &dyn Hub,
        repo: &str,
        queue: &Queue,
        msg: &Message,
    ) -> Result<Option<String>> {
        let id = &msg.env.id;
        if queue.holds(id) {
            let entry = queue.entry_of(id).filter(|_| queue.accepted(msg));
            return Ok(entry.map(str::to_owned));
        }
        let spent = Self::spent(hub, repo, id).await?;
        Ok(spent.and_then(|s| s.entry_of(msg)))
    }

    async fn spent(hub: &dyn Hub, repo: &str, id: &str) -> Result<Option<Spent>> {
        let key = queue::spent_key(repo, id)?;
        hub.doc_get(&key).await?.map(beside).transpose()
    }

    /// What is kept beside the queue of this ask and of its pull request.
    async fn past(&self, msg: &Message) -> Result<Past> {
        let mut past = Past::default();
        // Without a pull request it is refused.
        let Some(pr) = msg.env.about.as_ref().and_then(|a| a.pr) else {
            return Ok(past);
        };
        if !self.queue().holds(&msg.env.id) {
            past.spent = Self::spent(self.hub.as_ref(), &self.repo, &msg.env.id).await?;
        }
        let place = queue::place_key(&self.repo, msg.place.seq)?;
        past.place = self.beside(&place).await?.map(|p: SpentPlace| p.request);
        past.newest = self.beside(&queue::newest_key(&self.repo, pr)?).await?;
        Ok(past)
    }

    /// [unread::mend] of a document beside the queue (hgl-ai#5255).
    async fn mend(&self, doc: &Doc, new: Option<Value>, how: &str) -> Result<()> {
        unread::mend(self.hub.as_ref(), &self.mended, doc, new, how).await
    }

    /// [write_once] of what a save moves out of the dispatch document. One that is there and
    /// does not read, as `beside` says, is written anew: it would hold up every save. One that
    /// reads and says something else does, which is no fault of the ask that this save is for.
    async fn move_out(
        &self,
        key: &str,
        value: &Value,
        beside: impl Fn(&Value) -> Beside,
    ) -> Result<()> {
        let hub = self.hub.as_ref();
        match hub.doc_create(key, value.clone()).await {
            Err(HubError::Conflict { .. }) => {}
            created => return Ok(created.map(drop)?),
        }
        let old = hub.doc_get(key).await?;
        let old = old.with_context(|| format!("lost document {key}"))?;
        if old.value == *value {
            return Ok(());
        }
        match beside(&old.value) {
            Beside::Enough => Ok(()),
            Beside::Other => Err(anyhow::anyhow!("conflicting document {key}").context(BESIDE)),
            Beside::Less(new) => {
                let how = "written anew from the queue";
                self.mend(&old, Some(new), how).await
            }
        }
    }

    /// Give each spent request a document of its own before the queue lets it
    /// go. Each was taken for good, so this also holds if the save after it
    /// fails, and a delayed write of a former holder says the same.
    async fn archive(&self, spent: &BTreeMap<String, Accepted>) -> Result<()> {
        let hub = self.hub.as_ref();
        let mut newest = BTreeMap::<u64, Newest>::new();
        for (id, a) in spent {
            let key = queue::spent_key(&self.repo, id)?;
            let value = json!(a.spent(id));
            let beside = |old: &Value| match Spent::deserialize(old) {
                Ok(_) => Beside::Other,
                Err(_) => Beside::Less(value.clone()),
            };
            self.move_out(&key, &value, beside).await?;
            let key = queue::place_key(&self.repo, a.seq())?;
            let place = json!({"request": id});
            let beside = |old: &Value| match SpentPlace::deserialize(old) {
                Ok(_) => Beside::Other,
                Err(_) => Beside::Less(place.clone()),
            };
            self.move_out(&key, &place, beside).await?;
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
            let Ok(known) = Newest::deserialize(&old.value) else {
                let how = "written anew with the newest ask that this save moves";
                self.mend(&old, Some(json!(new)), how).await?;
                continue;
            };
            if known.seq < new.seq {
                hub.doc_update(&key, json!(new), old.revision).await?;
            }
        }
        Ok(())
    }

    /// Every change of the journal ends here. Its future is large, so it is boxed once
    /// here and not carried on the stack of each caller.
    fn save(&mut self, mut kept: Kept) -> BoxFuture<'_, Result<()>> {
        async move {
            let value = self.document(&mut kept).await?;
            let token = self.lease.revision();
            fenced_write(&mut self.lease, token, value).await?;
            self.kept = kept;
            self.published = false;
            self.publish_queue().await
        }
        .boxed()
    }

    /// [Self::save], where `allowed` is asked last before the journal is written. The kit's
    /// fenced write confirms the lease by a read of the hub, and the settings can change
    /// during that. So the lease is confirmed here, before `allowed`. Then one write at its
    /// revision saves, and a new lease is taken over from this one. The document names a holder
    /// all along, so a lander that waits for a release sees none (hgl-ai#7299). What the hub's
    /// own update reads first, and the way of the write, still come after `allowed`.
    fn save_if<'a>(
        &'a mut self,
        mut kept: Kept,
        allowed: &'a Allowed<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        async move {
            let value = self.document(&mut kept).await?;
            let name = self.lease.name().to_owned();
            let record = self.lease.record().clone();
            let lost = || LeaseError::LeaseLost { name: name.clone() };
            let token = self.lease.revision();
            // The revision alone does not show the lease: in a bucket that was made again another
            // holder's can have the same one.
            let mut held = self.lease.value().clone();
            held["_lease"] = json!(record);
            let doc = self.hub.doc_get(&name).await?;
            if doc.is_none_or(|doc| doc.revision != token || doc.value != held)
                || self.hub.clock().now() >= record.until
            {
                return Err(lost().into());
            }
            allowed()?;
            let mut saved = value.clone();
            saved["_lease"] = json!(record);
            self.hub.doc_update(&name, saved, token).await?;
            // After an error here it is saved, and the next request finds its answer.
            let hub = self.hub.clone();
            self.lease = lock_take_over(hub, &name, &record.holder, self.ttl, &record).await?;
            if self.lease.value() != &value {
                // Another holder came between.
                return Err(lost().into());
            }
            self.kept = kept;
            self.published = false;
            self.publish_queue().await
        }
        .boxed()
    }

    /// What a save of `kept` writes. What is moved out of it before that holds already.
    async fn document(&self, kept: &mut Kept) -> Result<Value> {
        kept.revise_members(&self.kept)?;
        Self::check_front(&kept.queue, kept.attempt.as_ref())?;
        if let Some(record) = &kept.attempt {
            record.check_train_gate(kept.train_gate.as_ref())?;
        }
        let batch = self.compact_batch;
        let spent = kept.queue.compact(&self.kept.queue, batch);
        self.archive(&spent).await?;
        // Only those that a save has made hold already.
        let saved = |f: &&Fence| self.kept.fences.contains(f);
        let old: Vec<_> = kept
            .fences
            .iter()
            .filter(saved)
            .take(batch)
            .cloned()
            .collect();
        for fence in &old {
            self.archive_fence(fence).await?;
        }
        kept.fences.retain(|f| !old.contains(f));
        let saved = |d: &&Dropped| self.kept.drops.contains(d);
        let old: Vec<_> = kept
            .drops
            .iter()
            .filter(saved)
            .take(batch)
            .cloned()
            .collect();
        for drop in &old {
            let key = Dropped::key(&self.repo, &drop.by)?;
            let beside = |old: &Value| drop.beside(old, &self.repo);
            self.move_out(&key, &json!(drop), beside).await?;
        }
        kept.drops.retain(|d| !old.contains(d));
        for id in self.kept.renewed.keys() {
            let record = format!("doc.lander.override.{id}");
            if self.hub.doc_get(&record).await?.is_some() {
                kept.renewed.remove(id);
            }
        }
        let asks = kept.queue.asks();
        kept.gates
            .retain(|gate| asks.iter().any(|ask| ask.request == gate.request));
        kept.train
            .retain(|m| asks.iter().any(|ask| ask.request == m.request));
        let pending = kept.queue.dropping().map(|ask| &ask.request);
        if kept.untold.as_ref() != pending {
            kept.untold = None;
        }
        kept.value()
    }

    pub(crate) fn review_wait(&self) -> &ReviewWait {
        &self.kept.review_wait
    }

    pub(crate) async fn save_review_wait(
        &mut self,
        gate: &TrainGate,
        wait: ReviewWait,
    ) -> Result<()> {
        ensure!(
            self.train_gate() == Some(gate),
            "train changed during review wait"
        );
        if wait == self.kept.review_wait {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.review_wait = wait;
        self.save(kept).await
    }

    pub async fn enqueue(&mut self, msg: &Message, intake: Time) -> Result<()> {
        let past = self.past(msg).await?;
        let id = &msg.env.id;
        let known = self.queue().holds(id) || past.spent.is_some();
        ensure!(
            known || !self.was_refused(id).await?,
            "this ask was refused before: ask again under another ID"
        );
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
            open.context(NotNow(
                "the refusal of the earlier ask is not stated yet. If it stays so, line 1 of \
                 that ask's status has the command that drops it",
            ))?;
        }
        self.save(kept).await
    }

    pub async fn withdraw(&mut self, item: &Value) -> Result<Withdrawal> {
        let mut kept = self.kept.clone();
        let action = kept.queue.withdraw(item)?;
        self.save(kept).await?;
        Ok(action)
    }

    /// `why` the last attempt holds up the others, with the operator's way past
    /// it (#4297). `now`: the forge's identity.
    pub fn stuck(&self, why: &anyhow::Error, now: &str) -> Stuck {
        let why = format!("{why:#}");
        match self.record() {
            Some(record) => record.stuck(&why, now),
            None => Stuck(why),
        }
    }

    /// Whether the last attempt, which is over, lets no other follow.
    pub async fn blocks(&self, remote: &Remotes) -> Option<Stuck> {
        let now = remote.identity().await.ok()?;
        self.follows(remote, &now).await.err()?.downcast().ok()
    }

    /// Set the last attempt aside for the override `by`, so that it holds up no
    /// other. Its own ask leaves the queue. The operator vouches that the forge is
    /// no copy, and for an attempt that is not over also says what became of it.
    /// The answer has that ask, and what was set aside. `allowed` is asked last before
    /// the mark moves, and again before the save.
    pub async fn set_aside(
        &mut self,
        by: &str,
        item: &Value,
        tail: &hub::StreamState,
        remote: &Remotes,
        named: &Aside,
        allowed: &Allowed<'_>,
    ) -> Result<(LandAsk, Value)> {
        let done = self.kept.dropped(self.hub.as_ref(), &self.repo, by);
        if let Some(done) = done.await? {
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
            Some(outcome) if record.train.is_some() => Some(
                self.fence_aside(&record, remote, named, outcome, allowed)
                    .await?,
            ),
            Some(_) => Some(remote.advance_mark_if(allowed).await?),
            None => None,
        };
        // An override has no entry to take out, and its head no ask to fence.
        let queued = record.over.is_none();
        let main = match record.on_primary(remote).await {
            Ok(true) => "main holds",
            Ok(false) => "main does not hold",
            Err(_) => "it is not known whether main holds",
        };
        ensure!(
            !open || named.outcome.is_some(),
            "{main} the landing of that attempt. Say which is right: run it again with \
             --outcome landed or --outcome missed"
        );
        let mut set_aside = json!({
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
        let missed = match named.outcome {
            Some(outcome) => outcome == Said::Missed,
            None => record.state == State::Missed,
        };
        if record.train.is_some() {
            set_aside["members"] = json!(record.asks().map(|a| a.pr).collect::<Vec<_>>());
            // The outcome is for the push. The drop names one entry only
            // (override.lander.v3). After a miss the others still wait.
        }
        if open && missed {
            kept.replace_gate(None);
        }
        if missed && !queued {
            self.end(&mut kept, &ask.request, Ended::SetAside).await?;
        }
        let mut confirmed = None;
        match (named.outcome, mark) {
            (Some(Said::Landed), Some(mark)) => {
                ensure!(
                    main == "main holds",
                    "{main} that landing, so it cannot be stated"
                );
                if queued {
                    kept.queue.withdraw(item)?;
                    kept.fence(&ask, tail, self.revision());
                }
                kept.counted.add(&record.nonce, Fate::Landed, first);
                // What is left is to state it, as after any landing.
                if let Some(train) = &mut record.train {
                    train.aside = Some(by.into());
                }
                // The operator's word stands in for the mark, which this primary
                // need not have.
                record.scoped = None;
                (record.primary, record.mark) = (named.receiver.clone(), mark);
                record.state = State::Landed;
                if record.train.is_some() {
                    set_aside["decision"] = json!(record.decision_digest()?);
                    confirmed = Some(json!(record));
                }
                kept.attempt = Some(record);
            }
            (Some(_), _) => {
                if queued {
                    kept.queue.withdraw(item)?;
                    kept.queue.settle(&ask, false)?;
                    kept.fence(&ask, tail, self.revision());
                }
                if let Some(fate) = self.missed() {
                    kept.counted.add(&record.nonce, fate, first);
                }
            }
            // It missed, and its ask waits for another attempt.
            (None, _) => {
                let asks = self.queue().asks().iter();
                let mut left = asks.filter(|a| self.refusing() != Some(*a));
                if let Some(left) = left.find(|a| a.request == ask.request) {
                    kept.queue.refuse(left)?;
                    kept.fence(&ask, tail, self.revision());
                }
            }
        }
        kept.drops.push(Dropped {
            by: by.into(),
            ask: ask.clone(),
            aside: Some(set_aside.clone()),
            confirmed,
        });
        self.save_if(kept, allowed).await?;
        Ok((ask, set_aside))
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
            aside: None,
        });
        self.save(kept).await?;
        self.state_refusal().await
    }

    /// Write `doc.lander.judgement.<repo>.<pr>` under this repository's lease by
    /// put-if-revision, only where it differs from the saved document (apart from
    /// `serial`). Returns the document's current `serial` and hub `revision`, with
    /// `changed = true` when a new revision was written and `changed = false` when
    /// the saved document already says the same.
    ///
    /// Read the saved judgement *before* confirming the private lease: if a newer
    /// holder took over and moved the revision, either `confirm` or `doc_update`
    /// fails and never overwrites it.
    pub async fn write_judgement(&self, pr: u64, mut doc: Value) -> Result<JudgementWrite> {
        ensure!(pr > 0, "invalid pull request");
        ensure!(
            doc.get("repo").and_then(Value::as_str) == Some(self.repo.as_str())
                && doc.get("pr").and_then(Value::as_u64) == Some(pr),
            "judgement does not match repository or pull request"
        );
        doc["serial"] = json!(1);
        ensure!(
            crate::schema::accepts("doc.lander.judgement.v1", &doc),
            "invalid land judgement"
        );
        let key = queue::judgement_key(&self.repo, pr)?;
        let previous = self.hub.doc_get(&key).await?;
        let serial = match &previous {
            None => 1,
            Some(old) => match old.value.get("serial").and_then(Value::as_u64) {
                Some(s) if s >= 1 => {
                    doc["serial"] = json!(s);
                    if old.value == doc {
                        return Ok(JudgementWrite {
                            serial: s,
                            revision: old.revision,
                            changed: false,
                        });
                    }
                    s.checked_add(1).context("judgement serial overflow")?
                }
                _ => 1,
            },
        };
        self.confirm().await?;
        doc["serial"] = json!(serial);
        let revision = match previous {
            None => self.hub.doc_create(&key, doc).await?,
            Some(old) => {
                if old
                    .value
                    .get("serial")
                    .and_then(Value::as_u64)
                    .is_none_or(|s| s == 0)
                {
                    unread::mend_replace(
                        self.hub.as_ref(),
                        &self.mended,
                        &old,
                        doc,
                        "written anew from the current judgement",
                    )
                    .await?
                } else {
                    self.hub.doc_update(&key, doc, old.revision).await?
                }
            }
        };
        Ok(JudgementWrite {
            serial,
            revision,
            changed: true,
        })
    }

    /// Whether `evt.lander.status` is already known to have been published for `written`.
    /// When `written` is unchanged and not yet marked told, confirms the repository lease
    /// before answering `Ok(false)` so an expired holder does not publish stale statuses.
    pub async fn judgement_told(&self, pr: u64, written: JudgementWrite) -> Result<bool> {
        ensure!(pr > 0, "invalid pull request");
        if written.changed {
            return Ok(false);
        }
        let target = (written.revision, written.serial);
        if self.told.lock().expect("told").get(&pr) == Some(&target) {
            return Ok(true);
        }
        let key = queue::told_key(&self.repo, pr)?;
        let saved = match self.hub.doc_get(&key).await {
            Ok(Some(doc)) => parse_told(&doc.value),
            Ok(None) | Err(HubError::Invalid(_)) => None,
            Err(e) => return Err(e.into()),
        };
        if let Some((old_rev, old_serial)) = saved {
            if (old_rev, old_serial) == target {
                self.told.lock().expect("told").insert(pr, target);
                return Ok(true);
            }
            if old_rev > written.revision {
                self.confirm().await?;
                self.told
                    .lock()
                    .expect("told")
                    .insert(pr, (old_rev, old_serial));
                return Ok(true);
            }
        }
        self.confirm().await?;
        Ok(false)
    }

    /// Record in `doc.lander.told.<repo>.<pr>` under this repository's lease that
    /// `evt.lander.status` was published for `written`. Never moves the marker backward
    /// past a newer judgement revision.
    pub async fn mark_judgement_told(&self, pr: u64, written: JudgementWrite) -> Result<()> {
        ensure!(pr > 0, "invalid pull request");
        let target = (written.revision, written.serial);
        let key = queue::told_key(&self.repo, pr)?;
        let previous = self.hub.doc_get(&key).await?;
        if let Some(old) = &previous
            && let Some((old_rev, old_serial)) = parse_told(&old.value)
            && (old_rev > written.revision || (old_rev, old_serial) == target)
        {
            self.told
                .lock()
                .expect("told")
                .insert(pr, (old_rev, old_serial));
            return Ok(());
        }
        self.confirm().await?;
        let value = told_value(written);
        match previous {
            None => {
                self.hub.doc_create(&key, value).await?;
            }
            Some(old) => {
                if parse_told(&old.value).is_none() {
                    self.mend(&old, Some(value), "written anew after publishing status")
                        .await?;
                } else {
                    self.hub.doc_update(&key, value, old.revision).await?;
                }
            }
        }
        self.told.lock().expect("told").insert(pr, target);
        Ok(())
    }
}

#[cfg(test)]
mod judgement_write_tests {
    use super::*;
    use crate::judgement::Ask;
    use crate::standing::{Standing, on};
    use hgl_ai_kit::hub::memory::MemoryHub;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const KEY: &str = "doc.lander.judgement.demo.40";
    const TOLD: &str = "doc.lander.told.demo.40";

    fn sample(through: u64, note: Option<&str>) -> Value {
        let mut st = Standing::default();
        st.rules = Some(17);
        st.settings = Some("[github.gate.demo]\n".into());
        for item in 1..=7 {
            st.take(item, Ok(()));
        }
        if let Some(why) = note {
            st.replace(2, on(2, why));
        }
        let ask = Ask {
            request: "land-40-1",
            place: 1,
            of: 1,
        };
        st.judgement_at(HEAD, through, Some(MAIN))
            .document("demo", 40, Some(12), Some(ask), 1)
    }

    #[tokio::test(start_paused = true)]
    async fn writes_once_per_change_continues_serial_after_restart_and_fences_former_holder()
    -> Result<()> {
        let (hub, clock) = MemoryHub::scripted();
        let ttl = crate::settings::seconds(60);
        let client = Arc::new(hub.connect("lander"));
        let j1 = Journal::acquire(client.clone(), "demo", "h1", ttl).await?;

        let first = sample(10, Some("waiting for review"));
        let w1 = j1.write_judgement(40, first.clone()).await?;
        assert!(w1.changed && w1.serial == 1);
        let same1 = j1.write_judgement(40, first.clone()).await?;
        assert!(!same1.changed && same1.serial == 1 && same1.revision == w1.revision);
        assert_eq!(
            hub.writes().iter().filter(|w| w.name == KEY).count(),
            1,
            "unchanged judgement must not write a second revision"
        );

        // Even with the same answer and lines, a newer `through` writes serial 2.
        let newer = sample(11, Some("waiting for review"));
        let w2 = j1.write_judgement(40, newer.clone()).await?;
        assert!(w2.changed && w2.serial == 2 && w2.revision > w1.revision);
        let same2 = j1.write_judgement(40, newer.clone()).await?;
        assert!(!same2.changed && same2.serial == 2 && same2.revision == w2.revision);
        assert_eq!(hub.writes().iter().filter(|w| w.name == KEY).count(), 2);

        // Restart: new holder reads the saved document, skips an identical write,
        // and continues the serial on the next change.
        j1.release().await?;
        let j2 = Journal::acquire(client.clone(), "demo", "h2", ttl).await?;
        let same_after = j2.write_judgement(40, newer.clone()).await?;
        assert!(!same_after.changed && same_after.serial == 2);
        let lands = sample(12, None);
        let w3 = j2.write_judgement(40, lands.clone()).await?;
        assert!(w3.changed && w3.serial == 3);
        let saved = client.doc_get(KEY).await?.expect("saved judgement");
        assert_eq!(saved.value["serial"], 3);
        assert_eq!(saved.value["answer"], "lands");
        assert_eq!(hub.writes().iter().filter(|w| w.name == KEY).count(), 3);

        // Former holder whose lease expired is stopped by confirm().
        clock.advance(ttl);
        let j3 = Journal::acquire(client.clone(), "demo", "h3", ttl).await?;
        let stale = sample(13, Some("from old holder"));
        assert!(
            j2.write_judgement(40, stale)
                .await
                .unwrap_err()
                .is::<LeaseError>()
        );
        assert_eq!(hub.writes().iter().filter(|w| w.name == KEY).count(), 3);

        // A delayed write that already passed confirm() fails on put-if-revision
        // once a newer holder advances the judgement document.
        let gate = hub.gate(&format!("put:{KEY}"));
        let delayed_doc = sample(14, Some("delayed"));
        let mut delayed = Box::pin(j3.write_judgement(40, delayed_doc));
        assert!(futures::poll!(&mut delayed).is_pending());
        gate.reached().await;
        clock.advance(ttl);
        let j4 = Journal::acquire(client.clone(), "demo", "h4", ttl).await?;
        let current_doc = sample(15, None);
        let w4 = j4.write_judgement(40, current_doc).await?;
        assert!(w4.changed && w4.serial == 4);
        gate.open();
        let err = delayed.await.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<HubError>(),
            Some(HubError::Conflict { .. })
        ));
        let saved = client.doc_get(KEY).await?.expect("saved judgement");
        assert_eq!(saved.value["serial"], 4);
        assert_eq!(saved.value["judged"]["through"], 15);
        j4.release().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn corrupt_judgement_document_is_mended_and_replaced() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let ttl = crate::settings::seconds(60);
        let client = Arc::new(hub.connect("lander"));
        client.doc_create(KEY, json!({"broken": true})).await?;
        let j = Journal::acquire(client.clone(), "demo", "h1", ttl).await?;
        let doc = sample(10, Some("waiting"));
        let w = j.write_judgement(40, doc).await?;
        assert!(w.changed && w.serial == 1);
        let saved = client.doc_get(KEY).await?.expect("mended");
        assert_eq!(saved.value["serial"], 1);
        assert_eq!(saved.revision, w.revision);
        assert!(crate::schema::accepts(
            "doc.lander.judgement.v1",
            &saved.value
        ));
        let kept = client.doc_keys("doc.lander.unread.").await?;
        assert_eq!(kept.len(), 1);
        j.release().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn told_marker_survives_restart_fences_expired_holder_and_mends_corruption() -> Result<()>
    {
        let (hub, clock) = MemoryHub::scripted();
        let ttl = crate::settings::seconds(60);
        let client = Arc::new(hub.connect("lander"));
        client.doc_create(TOLD, json!({"broken": true})).await?;
        let j1 = Journal::acquire(client.clone(), "demo", "h1", ttl).await?;

        let first = sample(10, Some("waiting"));
        let w1 = j1.write_judgement(40, first.clone()).await?;
        let same1 = j1.write_judgement(40, first.clone()).await?;
        // Corrupt told marker is treated as untold and mended on mark_judgement_told.
        assert!(!j1.judgement_told(40, same1).await?);
        j1.mark_judgement_told(40, w1).await?;
        assert!(j1.judgement_told(40, same1).await?);
        assert_eq!(client.doc_keys("doc.lander.unread.told.").await?.len(), 1);

        // Fresh holder sees the persisted told marker and never moves it backward.
        j1.release().await?;
        let j2 = Journal::acquire(client.clone(), "demo", "h2", ttl).await?;
        let same_after = j2.write_judgement(40, first).await?;
        assert!(j2.judgement_told(40, same_after).await?);

        let second = sample(11, None);
        let w2 = j2.write_judgement(40, second.clone()).await?;
        let same2 = j2.write_judgement(40, second).await?;
        assert!(!j2.judgement_told(40, same2).await?);
        j2.mark_judgement_told(40, w2).await?;
        // Marking an older revision is a no-op and keeps the newer marker.
        j2.mark_judgement_told(40, w1).await?;
        let saved = client.doc_get(TOLD).await?.expect("saved told");
        assert_eq!(saved.value["revision"], w2.revision.0);
        assert_eq!(saved.value["serial"], 2);

        // Expired holder is fenced on both judgement_told (when untold) and mark_judgement_told.
        clock.advance(ttl);
        let j3 = Journal::acquire(client.clone(), "demo", "h3", ttl).await?;
        let third = sample(12, Some("next"));
        let w3 = j3.write_judgement(40, third.clone()).await?;
        let same3 = j3.write_judgement(40, third).await?;
        assert!(
            j2.judgement_told(40, same3)
                .await
                .unwrap_err()
                .is::<LeaseError>()
        );
        assert!(
            j2.mark_judgement_told(40, w3)
                .await
                .unwrap_err()
                .is::<LeaseError>()
        );
        assert!(!j3.judgement_told(40, same3).await?);
        j3.mark_judgement_told(40, w3).await?;
        assert!(j3.judgement_told(40, same3).await?);
        j3.release().await?;
        Ok(())
    }
}
