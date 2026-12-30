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
    review_judge::{Judgement, Outcome},
    review_policy::{MAX_STAGES, is_id},
    risk::Proof,
    settings::Figures,
    standing::way_past,
    unread::{self, Mended},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Doc, Draft, Hub, HubError, Lease, LeaseError, LockRecord, Message, Revision, Time,
    fenced_write, hub, lock_acquire, lock_get, lock_take_over,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GateUnit {
    pub unit: String,
    pub platforms: Vec<String>,
}

/// One member as last staged. Only the order survives a restack.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct Admission {
    pub request: String,
    pub visit: String,
    pub after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<(Time, u64)>,
    pub staged: Staged,
    /// Earlier PRs in this train that touched a path of this member.
    pub overlaps: Vec<u64>,
    /// For v4, the member's own gate followed by the other targets of a wide gate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<GateUnit>,
    /// Only a deferred root recipe edit has this. Count landed trains,
    /// once in the same write that settles the push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_wait: Option<u32>,
}

/// A green gate's clock belongs to the exact gate. Exclusions outlive
/// replacement and are keyed by immutable queue request, never PR number.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewWait {
    pub since: Option<Time>,
    pub excluded: BTreeMap<String, BTreeSet<String>>,
    /// Roots held before testing. Older records contain only the exclusion
    /// map, so keep their original review requirement on replay.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub before_gate: BTreeSet<String>,
}

/// The admitted asks that remained open when the last train landed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrainWait {
    #[serde(with = "hgl_ai_kit::clock::compact")]
    since: Time,
    requests: BTreeSet<String>,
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

/// The active gate of one repository, as shown by land status.
#[derive(Debug, Serialize)]
pub struct TrainStatus {
    pub repo: String,
    pub members: Vec<u64>,
    pub refused_attempts: u64,
}

impl std::fmt::Display for TrainStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} train", self.repo)?;
        for pr in &self.members {
            write!(f, " #{pr}")?;
        }
        write!(f, ", refused attempts: {}", self.refused_attempts)
    }
}

/// Once recorded, this prefix owns the gate even as the queue grows.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrainGate {
    pub members: Vec<Admission>,
    /// Repository-only trains keep their original wire shape and request digest.
    /// Empty for unit trains, whose targets belong to each admission.
    pub platforms: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<Search>,
    /// A new admission or discarded search starts a distinct set of requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<String>,
}

/// Prefix lengths. The first incompatible member lies after `good` and
/// within `bad`. Keep its failed work even when the next probe passes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Search {
    pub good: usize,
    pub bad: usize,
    pub failure: crate::plan::TrainFailure,
    /// All failed siblings at the upper bound and every record behind
    /// the last passing probe. Both bounds must still hold to narrow.
    pub siblings: Vec<crate::plan::TrainFailure>,
    pub passed: BTreeMap<String, u64>,
}

/// What a red train has cost on this main, beyond the first build of each unit and platform.
/// It begins with the first repeat or refusal and stays until main moves, so that neither a
/// member set aside nor a restart begins the count anew.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Red {
    pub main: String,
    /// Without those of the gate of now.
    pub builds: usize,
    /// The gate of now follows by itself from one before: a probe, what a refusal left or the
    /// same members again. So its first builds are extra too.
    #[serde(default)]
    pub charged: bool,
    /// The requests of the last gate and of those that wait beside it, and which of them was
    /// refused for it.
    #[serde(default)]
    pub members: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back: Option<String>,
    /// Successor requests whose saved compiles stood above a refusal on this main.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub restack: BTreeSet<String>,
}

impl Red {
    /// Go on to this gate. It follows by itself if nobody joined and nobody left but by a
    /// refusal. One that waits beside it, as it conflicts with what is left, has not left.
    fn go_on(&mut self, gate: &TrainGate, queue: &Queue) {
        let mut next: BTreeSet<_> = gate.members.iter().map(|m| m.request.clone()).collect();
        let joined = next.iter().any(|new| !self.members.contains(new));
        let back = self.back.take();
        // Keep prior waiters without treating a later arrival as an old member.
        for ask in queue.asks() {
            if self.members.contains(&ask.request) {
                next.insert(ask.request.clone());
            }
        }
        let left = self
            .members
            .difference(&next)
            .any(|old| Some(old) != back.as_ref());
        self.charged = !joined && !left;
        self.restack
            .retain(|id| queue.asks().iter().any(|a| &a.request == id));
        self.members = next;
    }
}

/// The builds that one gate can have cost.
pub(crate) struct Cost<'a> {
    jobs: &'a TrainJobs,
    /// How many requests of each unit and platform a builder may have worked on.
    taken: BTreeMap<(&'a str, &'a str), usize>,
    pub(crate) charged: bool,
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

    pub(crate) fn tip(&self) -> &Staged {
        &self.members[self.width() - 1].staged
    }

    pub(crate) fn restart(&mut self) {
        self.search = None;
        self.restart = Some(hub::new_id());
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

/// Written before sending a request. Its owner and deadline still matter
/// if the last PR (which routed the job) is withdrawn or the reply is lost.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrainJob {
    /// Only legacy repository jobs omit the unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub build: String,
    pub platform: String,
    pub until: Time,
}

pub(crate) type TrainJobs = BTreeMap<String, TrainJob>;

/// The work that proved one target on one platform: its EVT places and the
/// revision of each record behind them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Proved {
    unit: String,
    platform: String,
    build: u64,
    verdict: u64,
    /// The earlier main that it was on, whose gate still counts ([crate::past]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    main: Option<String>,
    records: BTreeMap<String, u64>,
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

/// What the landing of an override rests on, in place of evidence. The request is
/// that of the record's ask, which is in no queue.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Over {
    /// Who asked.
    pub by: String,
    pub reason: String,
    /// Each line of the status that did not hold.
    pub unmet: Vec<Value>,
    /// Each unit that the change touches.
    pub units: Vec<GateUnit>,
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
    /// What changed. The landed event names it, if it is a unit.
    pub unit: GateUnit,
    /// All that was proved, which can be more than what changed. A record from
    /// before this field has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    proofs: Vec<Proved>,
    /// The designer's read, of a change that needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<crate::contract_read::Read>,
    pub review: Judgement,
    /// In a train the active queue entry is the last member. The single
    /// attempt owns every earlier entry until settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    train: Option<Box<SavedTrain>>,
    /// The whole mark of a scoped single landing, saved right before its push.
    /// Without it nothing scoped was pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scoped: Option<Box<Attempt>>,
    /// Of an override. Then `unit`, `proofs` and `review` state nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    over: Option<Over>,
    state: State,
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

/// Whether the receiver takes `landing-attempt.v6` for this landing: only for a
/// repository with one gate, passed on the main that the change lands on. The
/// others keep v1, which refuses more and never less.
fn takes_scope(gate: &Gate<'_>, proofs: &[Proved]) -> bool {
    gate.write_scoped
        && gate.rows.is_some_and(crate::plan::whole)
        && !proofs.is_empty()
        && proofs.iter().all(|p| p.main.is_none())
}

mod gate;
mod landed;
mod renew;
mod train;
pub use gate::{Asked, Gate, Work, Works};
pub(crate) use gate::{current_visit, platforms};
pub(crate) use landed::landed_id;
pub(crate) use renew::{NotRenewed, Renewal, Renewed};
use train::SavedTrain;
pub(crate) use train::{MemberCheck, TrainWork, publication_key, train_key};

const OTHER_PRIMARY: &str = "attempt is not bound to this primary";
const UNSETTLED: &str = "an earlier attempt is not settled";

/// Whether the answer of a `set-aside` says of which attempt it is and what became of that.
fn decides(aside: &Value) -> bool {
    let outcome = &aside["outcome"];
    aside["attempt"].as_str().is_some_and(hub::is_id)
        && match outcome.is_null() {
            // Only an attempt that was over needs no outcome ([Record::outstanding]).
            true => State::deserialize(&aside["state"])
                .is_ok_and(|state| matches!(state, State::Missed | State::Finished)),
            false => [Said::Landed, Said::Missed]
                .iter()
                .any(|said| *outcome == said.word()),
        }
}

/// An entry that an override dropped. The kit can run the way again, also after
/// a later drop.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Dropped {
    by: String,
    ask: LandAsk,
    /// What [Journal::set_aside] answered. The kit can ask again before it has
    /// recorded that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aside: Option<Value>,
    /// Private copy bound by the landed answer's digest. Keep it out of
    /// the override reply and validate it only when repairing the train.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed: Option<Value>,
}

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

    /// How much it says of what a `set-aside` answered: nothing, a part, or all.
    fn says(&self) -> u8 {
        self.aside.as_ref().map_or(0, says)
    }

    /// What this row makes of the document that it moves to. Only of the same ask can one be
    /// a more complete version of the other.
    fn beside(&self, old: &Value, repo: &str) -> Beside {
        let Some(known) = Self::known(old, repo, &self.by) else {
            let mut new = self.clone();
            // The ask is damaged there. The answer can be all the same, and a part of one
            // still shows that this was a `set-aside`.
            if old["by"] == self.by
                && says(&old["aside"]) > self.says()
                && !names_another(&old["ask"], &json!(self.ask))
                && !self
                    .aside
                    .as_ref()
                    .is_some_and(|own| contradicts(&old["aside"], own))
            {
                new.aside = Some(old["aside"].clone());
            }
            return Beside::Less(json!(new));
        };
        if known == *self {
            return Beside::Enough;
        }
        if known.ask != self.ask {
            return Beside::Other;
        }
        if let (Some(old), Some(own)) = (&known.aside, &self.aside)
            && contradicts(old, own)
        {
            return Beside::Other;
        }
        match (&known.confirmed, &self.confirmed) {
            (Some(old), Some(own)) if old != own => Beside::Other,
            // The stronger answer and its confirmation can be split
            // between the two copies in either direction.
            (Some(_), None) if known.says() < self.says() => Beside::Other,
            (None, Some(_)) if known.says() > self.says() => Beside::Other,
            (Some(_), None) => Beside::Enough,
            _ if known.says() > self.says() => Beside::Enough,
            _ => Beside::Less(json!(self)),
        }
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

/// How much this says of what a `set-aside` answered: nothing, a part, or all.
fn says(aside: &Value) -> u8 {
    match aside {
        Value::Null => 0,
        aside if !decides(aside) => 1,
        _ => 2,
    }
}

/// Whether two of these answers are of two attempts, or say two things of one.
fn contradicts(one: &Value, other: &Value) -> bool {
    let differ = |part: &str, reads: fn(&Value) -> bool| {
        let (one, other) = (&one[part], &other[part]);
        reads(one) && reads(other) && one != other
    };
    let is_word = |v: &Value| [Said::Landed, Said::Missed].iter().any(|s| *v == s.word());
    differ("attempt", |v| v.as_str().is_some_and(hub::is_id))
        || differ("outcome", is_word)
        || decides(one) && decides(other) && one != other
}

/// What the document has that a row of the queue moves to.
enum Beside {
    /// As much as the row, or more: it stays.
    Enough,
    /// Something else, so neither is known to be right.
    Other,
    /// Less, or it does not read: this is to be there.
    Less(Value),
}

/// Whether what still reads of both, where one is damaged, is of two asks.
fn names_another(one: &Value, other: &Value) -> bool {
    let differ = |part: &str, reads: fn(&Value) -> bool| {
        let (one, other) = (&one[part], &other[part]);
        reads(one) && reads(other) && one != other
    };
    differ("request", |v| v.as_str().is_some_and(hub::is_id))
        || differ("head", |v| v.as_str().is_some_and(crate::git::full_head))
        || differ("pr", |v| v.as_u64().is_some_and(|pr| pr > 0))
        || differ("repo", |v| v.as_str().is_some_and(hub::is_repo))
}

/// The document of an override's own drop is there and cannot be read. So the drop was saved,
/// and that is no refusal of it.
#[derive(Debug)]
pub struct UnreadDrop(String);

impl std::fmt::Display for UnreadDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnreadDrop {}

/// What a drop leaves. An unsettled push is settled first: landed, or dropped.
pub(crate) fn left(ask: &LandAsk, action: Withdrawal) -> Value {
    match action {
        Withdrawal::Removed => Value::Null,
        Withdrawal::Reconcile => json!({"dropping":ask.request}),
    }
}

/// How an override ended. The kit can run its way again before it has recorded that,
/// and other overrides can have followed by then.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    Landed(Merged),
    /// An operator set its attempt aside.
    SetAside,
}

/// The nonce of an attempt of this override. The mark commit has it, so the forge itself says
/// whose landing it is once the saved attempt is lost (hgl-ai#5283). It is as long as any other
/// nonce, since the command past an attempt has it and stays whole ([Record::stuck]).
fn override_nonce(request: &str) -> String {
    format!("{}-{}", &hub::new_id()[..15], request_digest(request))
}

fn request_digest(request: &str) -> String {
    attempt::digest(request.as_bytes())[..16].into()
}

/// The [request_digest] in this nonce. One from before it was there has none.
fn nonce_request(nonce: &str) -> Option<&str> {
    nonce.split_once('-').map(|(_, request)| request)
}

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
    /// The revision of the dispatch document that the drop was saved over. EVT can stand
    /// still from one drop to the next. 0: saved before this field.
    #[serde(default)]
    over: u64,
    /// A landing ended it. The document stays: see [Journal::end_fences].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ended: bool,
}

/// The document of a spent REQ place.
#[derive(Deserialize)]
struct SpentPlace {
    #[serde(deserialize_with = "request_id")]
    request: String,
}

/// One that names no request says nothing of the place, as one that does not read.
fn request_id<'de, D: serde::Deserializer<'de>>(from: D) -> Result<String, D::Error> {
    let id = String::deserialize(from)?;
    match hub::is_id(&id) {
        true => Ok(id),
        false => Err(serde::de::Error::custom("it names no request")),
    }
}

/// The documents of a pull request's fences.
fn fences_key(repo: &str, pr: u64) -> Result<String> {
    Ok(format!("doc.lander.fence.{}.{pr}.", queue::token(repo)?))
}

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

    fn end(&self) -> Self {
        Self {
            ended: true,
            ..self.clone()
        }
    }
}

const BESIDE: NotNow = NotNow("the lander cannot use a document beside its queue");

/// Read a document beside the queue. That it does not read says nothing of an ask, which can
/// even be for another pull request (hgl-ai#5258).
fn beside<T: DeserializeOwned>(doc: Doc) -> Result<T> {
    let Doc { name, value, .. } = doc;
    let read = serde_json::from_value(value);
    read.with_context(|| format!("{name} cannot be read"))
        .context(BESIDE)
}

/// Write a document that never changes.
async fn write_once(hub: &dyn Hub, key: &str, value: Value) -> Result<()> {
    match hub.doc_create(key, value.clone()).await {
        Ok(_) => Ok(()),
        Err(HubError::Conflict { .. }) => {
            let same = hub.doc_get(key).await?.is_some_and(|d| d.value == value);
            match same {
                true => Ok(()),
                false => Err(anyhow::anyhow!("conflicting document {key}").context(BESIDE)),
            }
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

/// A gate request, saved before it leaves (hgl-ai#5798). It stays when its entry leaves: the
/// builder can still be admitting it, and then only this names the build that a new head
/// or a failed sibling has to stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SentGate {
    pub build: String,
    /// The ID of the gate request, not of the ask.
    pub request: String,
    pub pr: u64,
    pub head: String,
    /// The main or the staged merge that it names.
    pub base: String,
    /// The life that it names, as its ID binds that too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub life: Option<u64>,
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
        if let (Some(red), Some(next)) = (&mut self.train_red, &gate) {
            red.go_on(next, &self.queue);
        }
        let moved =
            |red: &mut Red| matches!(&gate, Some(g) if g.members[0].staged.main != red.main);
        self.train_red.take_if(moved);
        if gate.is_some() {
            self.train_wait = None;
        }
        self.review_wait.since = None;
        self.train_gate = gate;
        self.train_refusals = 0;
        self.train_jobs.clear();
        self.train_answers.clear();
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
            restack: BTreeSet::new(),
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
            back: None,
        })
    }

    /// The dispatch document with this in it.
    fn value(&self) -> Result<Value> {
        let mut value = serde_json::to_value(&self.queue)?;
        value["attempt"] = json!(self.attempt);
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

/// Only a failed push gets the short retry, after settlement against Git.
#[derive(Debug)]
pub(crate) struct PushRefused(String);

impl std::fmt::Display for PushRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PushRefused {}

/// What this lander knows of its own outstanding push.
enum Sent {
    /// Nothing: another run of the lander made the attempt.
    Lost,
    /// It stopped before the push.
    No,
    /// The push has no answer yet.
    Pending,
    /// The push failed. The forge's own reason, where one came.
    Yes(Option<attempt::Refusal>),
}

/// An ask whose risk the forge is to read again before its attempt. It borrows
/// nothing of the journal, so a drop is taken while the forge is waited for.
pub struct Proving {
    hub: Arc<dyn Hub>,
    ask: LandAsk,
    /// When the lease ends.
    until: Time,
}

impl Proving {
    pub async fn wait(&self, gate: &Gate<'_>) -> Result<Proof> {
        gate.prove(self.hub.as_ref(), &self.ask, self.until).await
    }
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
}

/// State an event once under its id. What an earlier copy says is checked:
/// ids are shared with every other sender, and with the notes.
async fn state_once(hub: &dyn Hub, event: Draft) -> Result<()> {
    if let Some(group) = event.body.get("train_remaining") {
        let evt = hub.stream_state("evt.forge.pr").await?;
        ensure!(
            group["created"] == json!(evt.created)
                && group["after"]
                    .as_u64()
                    .is_some_and(|after| after <= evt.last),
            "train evidence belongs to a different EVT history"
        );
    }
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

/// How many of the refusals that cannot be stated are shown.
const SHOWN: usize = 3;

/// Whether the hub or the lease failed, and not only what was asked of the hub.
fn lost_hub(e: &anyhow::Error) -> bool {
    let invalid = matches!(e.downcast_ref(), Some(HubError::Invalid(_)));
    !invalid && (e.is::<HubError>() || e.is::<LeaseError>())
}

/// What a document under [queue::lost_under] holds. `told`: the refusal was stated, or the head
/// landed after all. So it is owed no more, whatever document still says so.
fn lost_mark(id: &str, told: bool) -> Value {
    match told {
        true => json!({"request": id, "told": true}),
        false => json!({"request": id}),
    }
}

/// Whether a document says that this ask was refused, and then whether that is over.
async fn marked_lost(hub: &dyn Hub, repo: &str, id: &str) -> Result<Option<bool>> {
    let found = find_spares(hub, &queue::lost_under(repo)?, id).await?;
    let says = |told| {
        found
            .docs
            .iter()
            .any(|doc| doc.value == lost_mark(id, told))
    };
    if let Some(told) = [true, false].into_iter().find(|told| says(*told)) {
        return Ok(Some(told));
    }
    let other = || {
        Some(format!(
            "{} does not name its ask",
            found.docs.first()?.name
        ))
    };
    match found.unread.clone().or_else(other) {
        Some(why) => Err(anyhow::Error::msg(why).context(BESIDE)),
        None => Ok(None),
    }
}

/// [marked_lost]. A document that does not name this ask says nothing of it.
async fn mark_of(hub: &dyn Hub, repo: &str, id: &str) -> Result<Option<bool>> {
    match marked_lost(hub, repo, id).await {
        Err(e) if e.is::<NotNow>() => Ok(None),
        marked => marked,
    }
}

/// The requests of these whose mark says that they were refused, and not that this is over.
async fn untold(hub: &dyn Hub, repo: &str, of: impl Fn(&str) -> bool) -> Result<BTreeSet<String>> {
    let under = queue::lost_under(repo)?;
    let keys = hub.doc_keys(&under).await?;
    let ids = keys.iter().filter_map(|key| queue::spare_id(&under, key));
    let mut ids: BTreeSet<_> = ids.filter(|id| of(id)).map(str::to_owned).collect();
    for id in ids.clone() {
        if mark_of(hub, repo, &id).await? != Some(false) {
            ids.remove(&id);
        }
    }
    Ok(ids)
}

/// Keep for good that this ask was refused, so that it is not taken when it comes again, and
/// whether that is over. A document there that does not say so is written over. Past one that
/// is no JSON the next name is used.
async fn mark_lost(hub: &dyn Hub, repo: &str, id: &str, told: bool) -> Result<()> {
    let mark = lost_mark(id, told);
    let Spares { docs, free, unread } = find_spares(hub, &queue::lost_under(repo)?, id).await?;
    // What was told stays told.
    if docs
        .iter()
        .any(|doc| doc.value == mark || doc.value == lost_mark(id, true))
    {
        return Ok(());
    }
    if let Some(why) = unread {
        tracing::warn!(repo, why = %crate::redact::redact(&why), "mark of a lost ask not read");
    }
    match docs.first() {
        Some(doc) => {
            hub.doc_update(&doc.name, mark, doc.revision).await?;
        }
        None => {
            let none = || anyhow::anyhow!("no document can mark {id} as lost").context(BESIDE);
            write_once(hub, &free.ok_or_else(none)?, mark).await?;
        }
    }
    Ok(())
}

/// A document of a lost ask. The inner error says why it cannot be read: the hub then
/// gives no revision of it either, so nothing can be written over it.
async fn read_spare(hub: &dyn Hub, key: &str) -> Result<Option<std::result::Result<Doc, String>>> {
    match hub.doc_get(key).await {
        Ok(doc) => Ok(doc.map(Ok)),
        Err(HubError::Invalid(why)) => Ok(Some(Err(why))),
        Err(e) => Err(e.into()),
    }
}

/// The documents of a request under its names. Any of them can be gone while a later one is
/// there.
struct Spares {
    /// Those that read.
    docs: Vec<Doc>,
    /// The first name that has no document.
    free: Option<String>,
    /// Why the first that does not read cannot be read.
    unread: Option<String>,
}

async fn find_spares(hub: &dyn Hub, under: &str, id: &str) -> Result<Spares> {
    let first = queue::spare_key(under, id, 0)?;
    let mut names = hub.doc_keys(&format!("{first}.")).await?;
    names.retain(|name| queue::spare_id(under, name) == Some(id));
    names.insert(0, first);
    let (mut docs, mut unread, mut taken) = (Vec::new(), None, BTreeSet::new());
    for name in names {
        match read_spare(hub, &name).await? {
            None => continue,
            Some(Ok(doc)) => docs.push(doc),
            Some(Err(why)) => {
                unread.get_or_insert(why);
            }
        }
        taken.insert(name);
    }
    let mut free = None;
    for spare in 0..queue::SPARES {
        let name = queue::spare_key(under, id, spare)?;
        if !taken.contains(&name) {
            free = Some(name);
            break;
        }
    }
    Ok(Spares { docs, free, unread })
}

/// Where the refusal of a request is owed.
async fn find_owed(hub: &dyn Hub, repo: &str, id: &str) -> Result<Spares> {
    find_spares(hub, &queue::owed_under(repo)?, id).await
}

/// This head landed, so what is owed of these requests, or of any other ask for it, is over:
/// each has what it asked for. `asked`: what a request asked for, where that is known. It says
/// more than the document, which can be damaged: one of another change is corrected and stays.
async fn end_owed(
    hub: &dyn Hub,
    repo: &str,
    (pr, head): (u64, &str),
    requests: &[String],
    asked: impl Fn(&str) -> Option<LandAsk>,
) -> Result<()> {
    let under = queue::owed_under(repo)?;
    for key in hub.doc_keys(&under).await? {
        let Some(id) = queue::spare_id(&under, &key) else {
            continue;
        };
        let doc = match read_spare(hub, &key).await? {
            None => continue,
            Some(doc) => doc.ok(),
        };
        let asked = asked(id);
        let same = match (&asked, &doc) {
            (Some(ask), _) => ask.pr == pr && ask.head == head,
            (None, Some(doc)) => doc.value["pr"] == pr && doc.value["head"] == head,
            (None, None) => false,
        };
        if same || requests.iter().any(|request| request == id) {
            // Before the document goes, as in [state_lost].
            mark_lost(hub, repo, id, true).await?;
            if let Some(doc) = &doc {
                end_doc(hub, doc).await?;
            }
        } else if let (Some(ask), Some(_)) = (&asked, &doc) {
            owe(hub, repo, ask, true).await?;
        }
    }
    Ok(())
}

/// Delete this document, unless it is gone or another one by now.
async fn end_doc(hub: &dyn Hub, doc: &Doc) -> Result<()> {
    match hub.doc_delete(&doc.name, doc.revision).await {
        Ok(()) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// This ask is lost: from now on it is refused, and that is to be stated ([state_lost]), unless
/// it was. It has a document of its own, so that no damage to the queue and no other ask touches
/// it. `sure`: the ask is as it was accepted, so it also corrects what is there. Else it only
/// mends what no longer names a head.
async fn owe(hub: &dyn Hub, repo: &str, ask: &LandAsk, sure: bool) -> Result<()> {
    let id = ask.request.as_str();
    if mark_of(hub, repo, id).await? == Some(true) {
        return Ok(());
    }
    let target = json!({"pr": ask.pr, "head": ask.head, "issue": ask.issue});
    let Spares { docs, free, .. } = find_owed(hub, repo, id).await?;
    if docs.is_empty() {
        let none = || anyhow::anyhow!("no document can owe the refusal of {id}").context(BESIDE);
        write_once(hub, &free.ok_or_else(none)?, target.clone()).await?;
    }
    for doc in docs {
        let names = LandAsk::named(repo, id, &doc.value).is_some();
        if doc.value != target && (sure || !names) {
            hub.doc_update(&doc.name, target.clone(), doc.revision)
                .await?;
        }
    }
    // After it, so that no mark is of an ask whose refusal nothing owes.
    mark_lost(hub, repo, id, false).await
}

/// State the refusal that this document owes, and end it. The answer says why it cannot be
/// stated. An error is of the hub.
async fn state_lost(hub: &dyn Hub, repo: &str, id: &str, doc: Doc) -> Result<Option<String>> {
    // The lander can have stopped between the two.
    mark_lost(hub, repo, id, false).await?;
    if mark_of(hub, repo, id).await? != Some(true) && !told_refused(hub, id).await? {
        // The issue is left out where it is none.
        let Some(ask) = LandAsk::named(repo, id, &doc.value) else {
            return Ok(Some(format!(
                "{} names no head of a pull request",
                doc.name
            )));
        };
        match state_once(hub, renew::lost_event(&ask)).await {
            Ok(()) => {}
            // Of this event alone.
            Err(e) if !lost_hub(&e) => {
                let why = format!(
                    "{repo}#{}: {id} is lost, and that cannot be stated: {e:#}",
                    ask.pr
                );
                return Ok(Some(why));
            }
            Err(e) => return Err(e),
        }
    }
    // Before the document goes: another one of it can be left that nobody can read or end.
    mark_lost(hub, repo, id, true).await?;
    end_doc(hub, &doc).await?;
    Ok(None)
}

/// Whether the hub still has the event of this ask's refusal. Any sender can take its ID.
async fn told_refused(hub: &dyn Hub, id: &str) -> Result<bool> {
    let told = hub.fetch(&crate::standing::refused_id(id)).await?;
    Ok(told.is_some_and(|m| {
        m.place.stream == hub::EVENTS
            && m.env.sender == "lander"
            && m.env.kind == "evt.lander.refused"
            && m.body["request"] == id
    }))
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

    /// Correct the target of each refusal that is owed by its request. Where only the mark says
    /// that one is owed, as its document is gone or cannot be read, it gets a document again. A
    /// later save moves the request out of the queue, and then nothing else says what it was for.
    async fn mend_owed(&mut self) -> Result<()> {
        let (hub, repo) = (self.hub.clone(), self.repo.clone());
        let (hub, queue) = (hub.as_ref(), self.kept.queue.clone());
        let work = async {
            let mut owed = untold(hub, &repo, |id| queue.asked(id).is_some()).await?;
            let under = queue::owed_under(&repo)?;
            for key in hub.doc_keys(&under).await? {
                if let Some(id) = queue::spare_id(&under, &key)
                    && let Some(Ok(_)) = read_spare(hub, &key).await?
                {
                    owed.insert(id.to_owned());
                }
            }
            for ask in owed.iter().filter_map(|id| queue.asked(id)) {
                owe(hub, &repo, &ask, true).await?;
            }
            anyhow::Ok(())
        };
        self.while_held(work).await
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

    /// What the override `by` dropped or set aside, and what that left, read
    /// without the lease.
    pub async fn dropped(hub: &dyn Hub, repo: &str, by: &str) -> Result<Option<(LandAsk, Value)>> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let doc = hub.doc_get(&name).await?;
        match doc.filter(|d| d.value.get("asks").is_some()) {
            Some(doc) => {
                let kept = Self::restore(repo, &doc.value)?;
                let done = kept.dropped(hub, repo, by).await?;
                Ok(done.map(|d| d.after(&kept.queue)))
            }
            None => Ok(None),
        }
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
            ahead: part(value, "compile_ahead")?.unwrap_or_default(),
            queue,
            attempt,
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
            train_red: part(value, "train_red")?,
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
    /// How the override `by` ended, until the kit has recorded its answer.
    pub fn ended(&self, by: &str) -> Option<&Ended> {
        self.kept.ends.get(by)
    }
    /// [Self::ended] by the saved journal, without its lease. The inner `None`: a push
    /// of the override waits to be settled.
    pub async fn of_override(hub: &dyn Hub, repo: &str, by: &str) -> Result<Option<Option<Ended>>> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(None);
        };
        if let Some(ended) = doc.value["ends"].get(by) {
            return Ok(Some(Some(serde_json::from_value(ended.clone())?)));
        }
        let attempt = &doc.value["attempt"];
        let open = attempt["over"].is_object()
            && attempt["ask"]["request"] == by
            && (attempt["state"] == "Dispatched" || attempt["state"] == "Landed");
        Ok(open.then_some(None))
    }
    /// Keep how the override `by` ended. Those that the kit has recorded go.
    async fn end(&self, kept: &mut Kept, by: &str, ended: Ended) -> Result<()> {
        for id in self.kept.ends.keys() {
            let record = format!("doc.lander.override.{id}");
            if self.hub.doc_get(&record).await?.is_some() {
                kept.ends.remove(id);
            }
        }
        kept.ends.insert(by.into(), ended);
        Ok(())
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
    /// What became of an attempt that did not land. `None`: it was never pushed.
    fn missed(&self) -> Option<Fate> {
        match &self.sent {
            Sent::No => None,
            Sent::Lost => Some(Fate::Lost),
            Sent::Pending => Some(Fate::Unknown),
            Sent::Yes(refusal) => Some(Fate::refused(refusal.clone(), self.reason_chars)),
        }
    }
    /// The merge of the last landing that is stated, and the forge's identity then.
    pub fn stated(&self) -> Option<(String, String)> {
        let done = self.record().filter(|r| r.state == State::Finished)?;
        Some((done.staged.merge.clone(), done.primary.clone()))
    }
    /// The entry whose refusal is not stated yet.
    pub fn refusing(&self) -> Option<&LandAsk> {
        self.kept.refusal.as_ref().map(|r| &r.ask)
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
    /// Which lease this is. A save can give up the lease and take another one
    /// ([Self::save_if]), and a holder can have come between.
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

    /// Whether this ask was refused, where neither the queue nor a [Spent] document knows it:
    /// a `queue-renew` can have lost both. The hub gives an ask again until it is taken,
    /// however old, and keeps events for a time only, so the document counts first
    /// (hgl-ai#5258).
    async fn was_refused(&self, id: &str) -> Result<bool> {
        let hub = self.hub.as_ref();
        if marked_lost(hub, &self.repo, id).await?.is_some() {
            return Ok(true);
        }
        match find_owed(hub, &self.repo, id).await? {
            Spares { docs, .. } if !docs.is_empty() => Ok(true),
            Spares {
                unread: Some(why), ..
            } => Err(anyhow::Error::msg(why).context(BESIDE)),
            _ => told_refused(hub, id).await,
        }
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

    /// A document beside the queue. One that does not read goes: it would refuse each ask
    /// that it concerns, for good.
    async fn beside<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(doc) = self.hub.doc_get(key).await? else {
            return Ok(None);
        };
        if let Ok(read) = T::deserialize(&doc.value) {
            return Ok(Some(read));
        }
        self.mend(&doc, None, "what it said is not known any more")
            .await?;
        Ok(None)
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

    /// The same for a fence. A later drop of the head can have replaced it.
    async fn archive_fence(&self, fence: &Fence) -> Result<()> {
        let hub = self.hub.as_ref();
        let key = fence.key(&self.repo)?;
        let Some(old) = hub.doc_get(&key).await? else {
            hub.doc_create(&key, json!(fence)).await?;
            return Ok(());
        };
        let Ok(known) = Fence::deserialize(&old.value) else {
            let how = "written anew from the queue";
            return self.mend(&old, Some(json!(fence)), how).await;
        };
        if known.at() < fence.at() {
            hub.doc_update(&key, json!(fence), old.revision).await?;
        }
        Ok(())
    }

    /// A landing ends the fences of its pull request. Each stays as a document that says so,
    /// also one that was still in the dispatch document: a former holder's
    /// [Self::archive_fence] can be on its way, without the lease, and would bring back one
    /// that is not there (hgl-ai#5255).
    ///
    /// This holder can be the former one by now, and the next one can have archived a later
    /// drop. So the lease is confirmed between the reads and the writes: a drop that is later
    /// than that has moved the revision.
    async fn end_fences(&self, pr: u64) -> Result<()> {
        for fence in self.kept.fences.iter().filter(|f| f.pr == pr) {
            self.archive_fence(fence).await?;
        }
        let mut docs = Vec::new();
        for key in self.hub.doc_keys(&fences_key(&self.repo, pr)?).await? {
            docs.extend(self.hub.doc_get(&key).await?);
        }
        self.confirm().await?;
        for doc in docs {
            match Fence::deserialize(&doc.value) {
                Ok(fence) if fence.ended => {}
                Ok(fence) => {
                    let end = json!(fence.end());
                    self.hub.doc_update(&doc.name, end, doc.revision).await?;
                }
                Err(_) => self.mend(&doc, None, "a landing ended the fence").await?,
            }
        }
        Ok(())
    }

    async fn save(&mut self, mut kept: Kept) -> Result<()> {
        let value = self.document(&mut kept).await?;
        let token = self.lease.revision();
        fenced_write(&mut self.lease, token, value).await?;
        self.kept = kept;
        self.published = false;
        self.publish_queue().await
    }

    /// [Self::save], where `allowed` is asked last before the journal is written. The kit's
    /// fenced write confirms the lease by a read of the hub, and the settings can change
    /// during that. So the lease is confirmed here, before `allowed`. Then one write at its
    /// revision saves and gives up the lease, which is taken again after it. What the hub's
    /// own update reads first, and the way of the write, still come after `allowed`.
    async fn save_if(&mut self, mut kept: Kept, allowed: &Allowed<'_>) -> Result<()> {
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
        self.hub.doc_update(&name, value.clone(), token).await?;
        // After an error here it is saved, and the next request finds its answer.
        self.lease = lock_acquire(self.hub.clone(), &name, &record.holder, self.ttl).await?;
        if self.lease.value() != &value {
            // Another holder came between.
            return Err(lost().into());
        }
        self.kept = kept;
        self.published = false;
        self.publish_queue().await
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

    /// The main that each gate of an open ask was last asked for on.
    pub fn gates(&self) -> &[AskedOn] {
        &self.kept.gates
    }

    pub(crate) fn sent(&self) -> &[SentGate] {
        &self.kept.sent
    }

    pub(crate) fn ahead(&self) -> &crate::ahead::Book {
        &self.kept.ahead
    }

    pub(crate) fn restacking(&self, request: &str) -> bool {
        self.kept
            .train_red
            .as_ref()
            .is_some_and(|red| red.restack.contains(request))
    }

    /// Charge once, in the same revision as the first durable send intent.
    pub(crate) async fn pin_ahead(
        &mut self,
        book: &crate::ahead::Book,
        gate: &TrainGate,
        extra: usize,
    ) -> Result<()> {
        if extra == 0 {
            return self.save_ahead(book).await;
        }
        ensure!(self.train_gate() == Some(gate), "compile gate changed");
        let mut kept = self.kept.clone();
        kept.red(gate).builds += extra;
        kept.ahead = book.clone();
        self.save(kept).await
    }

    pub(crate) async fn refuse_compile(
        &mut self,
        ask: &LandAsk,
        body: Value,
        aside: SetAside,
    ) -> Result<()> {
        ensure!(
            self.kept.refusal.is_none() && !self.outstanding(),
            "another decision is pending"
        );
        self.queue().refusable(ask)?;
        let mut kept = self.kept.clone();
        if let Some(gate) = self.train_gate() {
            let red = kept.red(gate);
            if gate.members.iter().any(|m| m.request == ask.request) {
                red.back = Some(ask.request.clone());
            }
            let above = self
                .ahead()
                .rows
                .iter()
                .skip_while(|p| p.member.request != ask.request)
                .skip(1);
            red.restack.extend(
                above
                    .filter(|p| !p.jobs.is_empty())
                    .map(|p| p.member.request.clone()),
            );
        }
        kept.refusal = Some(Refusal {
            ask: ask.clone(),
            body,
            aside: Some(aside),
        });
        self.save(kept).await?;
        self.state_refusal().await
    }

    pub(crate) async fn save_ahead(&mut self, book: &crate::ahead::Book) -> Result<()> {
        if self.ahead() == book {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.ahead = book.clone();
        self.save(kept).await
    }

    pub(crate) fn train(&self) -> &[Admission] {
        &self.kept.train
    }

    pub(crate) fn train_refusals(&self) -> u64 {
        self.kept.train_refusals
    }

    pub(crate) fn train_wait(&self) -> Option<&TrainWait> {
        self.kept.train_wait.as_ref()
    }

    pub(crate) fn train_gate(&self) -> Option<&TrainGate> {
        self.kept.train_gate.as_ref()
    }

    pub(crate) fn train_place(&self) -> bool {
        self.kept.train_place
    }

    pub(crate) async fn set_train_place(&mut self, reserved: bool) -> Result<()> {
        if self.kept.train_place == reserved {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.train_place = reserved;
        self.save(kept).await
    }

    pub(crate) fn train_answers(&self) -> &crate::plan::Asked {
        &self.kept.train_answers
    }

    pub(crate) fn train_spent(&self) -> (usize, bool) {
        self.kept.spent()
    }

    pub(crate) fn train_jobs(&self) -> &TrainJobs {
        &self.kept.train_jobs
    }

    pub(crate) async fn sending_train(
        &mut self,
        gate: &TrainGate,
        requests: &[Draft],
        until: Time,
    ) -> Result<()> {
        ensure!(
            self.train_gate() == Some(gate) && self.train().starts_with(&gate.members),
            "train changed before its gate"
        );
        let mut kept = self.kept.clone();
        for request in requests {
            let id = request.id.as_ref().context("missing train request ID")?;
            let build = request.body["id"]
                .as_str()
                .context("missing train build ID")?;
            let platform = crate::builds::platform(&request.body);
            let unit = request.body["unit"]
                .as_str()
                .context("missing train unit")?;
            ensure!(
                gate.unit_train() || unit == crate::plan::REPOSITORY,
                "unexpected train unit"
            );
            kept.train_jobs.insert(
                id.clone(),
                TrainJob {
                    unit: gate.unit_train().then(|| unit.to_owned()),
                    build: build.into(),
                    platform,
                    until,
                },
            );
        }
        gate.check_jobs(&kept.train_jobs)?;
        self.save(kept).await
    }

    /// The pause arrived during the send fence. Still under the slot
    /// lock, before any request left, restore even prior retry deadlines.
    pub(crate) async fn unsent_train(&mut self, gate: &TrainGate, jobs: TrainJobs) -> Result<()> {
        ensure!(self.train_gate() == Some(gate), "train changed before send");
        let mut kept = self.kept.clone();
        kept.train_jobs = jobs;
        self.save(kept).await
    }

    pub(crate) async fn save_train_answers(
        &mut self,
        gate: &TrainGate,
        replies: crate::plan::Asked,
    ) -> Result<()> {
        ensure!(
            self.train_gate() == Some(gate),
            "train changed during gate requests"
        );
        let mut kept = self.kept.clone();
        kept.train_answers.extend(replies);
        self.save(kept).await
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

    pub(crate) async fn save_train(
        &mut self,
        train: Vec<Admission>,
        gate: Option<TrainGate>,
        reviews: ReviewWait,
    ) -> Result<()> {
        if self.kept.train == train
            && self.kept.train_gate == gate
            && self.kept.review_wait == reviews
        {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.train = train;
        kept.review_wait = reviews;
        if kept.train_gate != gate {
            kept.replace_gate(gate);
        }
        self.save(kept).await
    }

    /// Save these before their requests leave. Each replaces the earlier one of its gate,
    /// and a changed one goes last: they are in the order asked for.
    pub async fn ask_gates(&mut self, gates: Vec<AskedOn>) -> Result<()> {
        let mut kept = self.kept.clone();
        for new in gates {
            let of = |old: &AskedOn| old.is_of(&new.request, &new.unit, &new.platform);
            // More than one can be saved, where the document was edited.
            if !kept.gates.iter().filter(|old| of(old)).eq([&new]) {
                kept.gates.retain(|old| !of(old));
                kept.gates.push(new);
            }
        }
        if kept.gates == self.kept.gates {
            return Ok(());
        }
        self.save(kept).await
    }

    /// Like [Self::ask_gates], promoting any matching `pending` row on the same `main` to
    /// live in place so a request claimed before a timeout keeps its original dispatch order.
    pub async fn promote_gates(&mut self, gates: Vec<AskedOn>) -> Result<()> {
        self.send_gates(gates, Vec::new(), &BTreeSet::new()).await
    }

    /// [Self::promote_gates], with the requests that are to leave now. `over`: the builds of
    /// earlier ones that need no row any more. That alone is worth no write.
    pub(crate) async fn send_gates(
        &mut self,
        gates: Vec<AskedOn>,
        sent: Vec<SentGate>,
        over: &BTreeSet<String>,
    ) -> Result<()> {
        let mut kept = self.kept.clone();
        for new in gates {
            let of = |old: &AskedOn| old.is_of(&new.request, &new.unit, &new.platform);
            if kept.gates.iter().filter(|old| of(old)).eq([&new]) {
                continue;
            }
            if new.pending
                && kept
                    .gates
                    .iter()
                    .any(|old| of(old) && !old.pending && old.main == new.main)
            {
                continue;
            }
            let pos = kept
                .gates
                .iter()
                .position(|old| of(old) && old.pending && old.main == new.main && !new.pending);
            kept.gates.retain(|old| !of(old));
            match pos {
                Some(at) => kept.gates.insert(at.min(kept.gates.len()), new),
                None => kept.gates.push(new),
            }
        }
        for new in sent {
            if !kept.sent.contains(&new) {
                kept.sent.push(new);
            }
        }
        if kept.gates == self.kept.gates && kept.sent == self.kept.sent {
            return Ok(());
        }
        kept.sent.retain(|row| !over.contains(&row.build));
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

    /// [Self::dropped] under the lease.
    pub async fn dropped_by(&self, by: &str) -> Result<Option<(LandAsk, Value)>> {
        let done = self.kept.dropped(self.hub.as_ref(), &self.repo, by).await?;
        Ok(done.map(|d| d.after(self.queue())))
    }

    /// [Self::withdraw] for the override `by`, whose answer is saved with it.
    /// `None`: there is no such entry. After an error the drop may be saved.
    /// Ask again under a new lease: that fences a write still on its way.
    /// `tail`: EVT as it was before this drop. `allowed` is asked last before the save.
    pub async fn drop_ask(
        &mut self,
        by: &str,
        item: &Value,
        tail: &hub::StreamState,
        allowed: &Allowed<'_>,
    ) -> Result<Option<(LandAsk, Withdrawal)>> {
        let done = self.kept.dropped(self.hub.as_ref(), &self.repo, by);
        if let Some(done) = done.await? {
            return Ok(Some(done.answer(self.queue())));
        }
        let ask = self.queue().asks().iter().find(|a| a.matches_item(item));
        let Some(ask) = ask.cloned() else {
            return Ok(None);
        };
        let mut kept = self.kept.clone();
        // Its refusal could not be stated, and is not tried again (#4306). What keeps the
        // visit out is decided all the same, and the refusal has the only copy.
        if let Some(refusal) = kept.refusal.take_if(|r| r.ask == ask)
            && let Some(aside) = &refusal.aside
        {
            aside.write(self.hub.as_ref()).await?;
        }
        if ask.under_way {
            // The operator's record tells of it from now on.
            kept.untold = None;
        }
        let action = kept.queue.withdraw(item)?;
        kept.drops.push(Dropped {
            by: by.into(),
            ask: ask.clone(),
            aside: None,
            confirmed: None,
        });
        kept.fence(&ask, tail, self.revision());
        self.save_if(kept, allowed).await?;
        Ok(Some((ask, action)))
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
        let key = format!("{}{task}.{head}", fences_key(&self.repo, pr)?);
        let doc = self.hub.doc_get(&key).await?;
        let moved = doc.as_ref().and_then(|d| Fence::deserialize(&d.value).ok());
        let fences = self.kept.fences.iter();
        let fences = fences.filter(|f| (f.pr, f.task, &*f.head) == (pr, task, head));
        // Where the dispatch document was edited, it can have more than one, and one that is
        // older than the fence's own document.
        if let Some(fence) = fences.chain(&moved).max_by_key(|f| f.at()) {
            return Ok((!fence.ended).then(|| after(fence)));
        }
        let Some(doc) = doc else {
            return Ok(None);
        };
        // Where the drop was is not known, so only a push from now on ends it.
        let evt = self.hub.stream_state("evt.>").await?;
        let fence = Fence {
            pr,
            task,
            head: head.into(),
            after: evt.last,
            made: Some(evt.created),
            over: self.revision().0,
            ended: false,
        };
        let how = "the head counts as dropped now";
        self.mend(&doc, Some(json!(fence)), how).await?;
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
            aside: None,
        });
        self.save(kept).await?;
        self.state_refusal().await
    }

    /// State the saved refusal, then let its entry go.
    pub async fn state_refusal(&mut self) -> Result<()> {
        let Some(refusal) = self.kept.refusal.clone() else {
            return Ok(());
        };
        if let Some(aside) = &refusal.aside {
            aside.write(self.hub.as_ref()).await?;
        }
        let event = Draft::new("evt.lander.refused", refusal.body)
            .id(crate::standing::refused_id(&refusal.ask.request))
            .about(refusal.ask.about());
        state_once(self.hub.as_ref(), event).await?;
        let mut kept = self.kept.clone();
        kept.queue.refuse(&refusal.ask)?;
        kept.refusal = None;
        self.save(kept).await
    }

    /// State the refusal of each lost ask that is owed. The answer says why some cannot be
    /// stated, as where the event's ID is taken or the document is damaged: they stay owed, and
    /// nothing waits for them. An error is of the hub or of the save.
    pub async fn state_owed(&mut self) -> Result<Option<String>> {
        if !self.owes {
            return Ok(None);
        }
        let (hub, repo) = (self.hub.clone(), self.repo.clone());
        let hub = hub.as_ref();
        let under = queue::owed_under(&repo)?;
        let keys = async { anyhow::Ok(hub.doc_keys(&under).await?) };
        let (mut left, mut unstated) = (false, Vec::new());
        let keys = self.while_held(keys).await?;
        for key in &keys {
            let Some(id) = queue::spare_id(&under, key) else {
                unstated.push(format!("{key} names no request"));
                continue;
            };
            // The refusal that was decided for it is stated, and ends this too.
            if self.refusing().is_some_and(|ask| ask.request == id) {
                left = true;
                continue;
            }
            let mut doc = match self.while_held(read_spare(hub, key)).await? {
                None => continue,
                Some(doc) => doc,
            };
            // It landed, and that is stated. So nothing is owed of it.
            let landed = |r: &&Record| r.state == State::Finished && r.ask.request == id;
            if self.record().filter(landed).is_some() {
                self.while_held(mark_lost(hub, &repo, id, true)).await?;
                if let Ok(doc) = &doc {
                    self.while_held(end_doc(hub, doc)).await?;
                }
                continue;
            }
            // It is refused, so it cannot land.
            let mut open = self.queue().asks().iter();
            let open = open.find(|ask| ask.request == id && !ask.under_way);
            let open = open.cloned();
            let mut ask = open.clone();
            if ask.is_none()
                && doc.is_err()
                && self.while_held(mark_of(hub, &repo, id)).await? == Some(false)
            {
                // Its request can still say what the document no longer does.
                ask = self.queue().asked(id);
            }
            if let Some(ask) = ask {
                // What is owed is as the entry has it before that goes.
                self.while_held(owe(hub, &repo, &ask, true)).await?;
                if let Some(open) = &open {
                    let mut kept = self.kept.clone();
                    kept.queue.refuse(open)?;
                    self.save(kept).await?;
                }
                let owed = self.while_held(find_owed(hub, &repo, id)).await?;
                // What was there before has its own turn.
                let new = owed
                    .docs
                    .into_iter()
                    .filter(|doc| !keys.contains(&doc.name));
                for owed in new {
                    let stated = state_lost(hub, &repo, id, owed);
                    unstated.extend(self.while_held(stated).await?);
                }
                match self.while_held(read_spare(hub, key)).await? {
                    None => continue,
                    Some(now) => doc = now,
                }
            }
            match doc {
                Ok(doc) => {
                    let stated = state_lost(hub, &repo, id, doc);
                    unstated.extend(self.while_held(stated).await?);
                }
                Err(why) => unstated.push(format!("{key} cannot be read: {why}")),
            }
        }
        self.owes = left || !unstated.is_empty();
        let more = unstated.len().saturating_sub(SHOWN);
        unstated.truncate(SHOWN);
        if more > 0 {
            unstated.push(format!("and {more} more"));
        }
        Ok((!unstated.is_empty()).then(|| unstated.join("; ")))
    }

    /// The identity of the forge, where an attempt can be made on it. Before any
    /// write: the receiver that answered for the change takes it.
    async fn primary(&self, remote: &Remotes, gate: &Gate<'_>) -> Result<String> {
        let primary = remote.identity().await?;
        if let Ok(asked) = gate.asked {
            ensure!(asked.receiver == primary, OTHER_PRIMARY);
        }
        self.follows(remote, &primary).await?;
        Ok(primary)
    }

    /// The ask of this head, for the proof that [Self::dispatch] needs. A copy of the
    /// forge gets no read of the risk either.
    pub async fn proving(
        &mut self,
        remote: &Remotes,
        gate: &Gate<'_>,
        staged: &Staged,
    ) -> Result<Proving> {
        self.primary(remote, gate).await?;
        ensure!(self.overriding().is_none(), UNSETTLED);
        self.refresh().await?;
        let ask = self.to_dispatch(staged)?;
        // Not worth a read of the forge where it cannot begin.
        self.kept.queue.clone().begin(&ask)?;
        Ok(Proving {
            hub: self.hub.clone(),
            ask,
            until: self.until(),
        })
    }

    fn to_dispatch(&self, staged: &Staged) -> Result<LandAsk> {
        let mut asks = self.queue().asks().iter();
        let ask = asks.find(|a| a.pr == staged.pr && a.head == staged.head);
        let ask = ask.context("not queued")?;
        ensure!(self.refusing() != Some(ask), "the ask is being refused");
        Ok(ask.clone())
    }

    /// Re-read the retained policy under the lease. Save the exact review,
    /// task, gate and one-use Git mark before the only push of this attempt.
    /// On any ambiguous result the next action is recovery, never a resend.
    /// `proof`: of [Self::proving], for this one attempt.
    /// `read`: how far EVT was read, after the last call of `current_evt`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_>,
        proof: &Proof,
        current_evt: impl AsyncFn() -> Result<u64>,
        read: impl Fn() -> u64,
    ) -> Result<()> {
        self.sent = Sent::No;
        // Again: the forge was waited for since [Self::proving].
        let primary = self.primary(remote, gate).await?;
        ensure!(self.overriding().is_none(), UNSETTLED);
        self.refresh().await?;
        let mut kept = self.kept.clone();
        let ask = self.to_dispatch(&staged)?;
        let active = kept.queue.begin(&ask)?;
        let (decision, _) = gate
            .check(
                self.hub.as_ref(),
                remote,
                &ask,
                &staged,
                &mark,
                proof,
                None,
                &current_evt,
            )
            .await?;
        let asked = gate.asked.map_err(|why| anyhow::anyhow!("{why}"))?;
        ensure!(
            decision.flow.mark.is_none(),
            "flow rules changed, re-form as a train"
        );
        let before = decision.before(self.hub.as_ref()).await?;
        self.unspent(&staged, &mark, &primary)?;
        let mut record = Record {
            ask: active,
            staged,
            primary,
            mark,
            nonce: hub::new_id(),
            review: decision.review.clone(),
            train: None,
            scoped: None,
            unit: decision.changed()?.clone(),
            proofs: decision.proofs(),
            read: decision.read.clone(),
            over: None,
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
                proof,
                None,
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
            repo: None,
            issue: None,
            pr: record.staged.pr,
            base: record.staged.main.clone(),
            head: record.staged.head.clone(),
            visit: asked.visit.clone(),
            by: By::Rules,
            evidence: Some(current.evidence(asked, before, read())),
        };
        let attempt = if takes_scope(gate, &record.proofs) {
            let task = record.ask.task();
            let mark =
                Attempt::scoped(&record.primary, &record.nonce, land, &record.ask.repo, task);
            record.scoped = Some(Box::new(mark.clone()));
            self.save_mark(&record).await?;
            // The save took time after the last read of the documents.
            current.unchanged(hub.as_ref()).await?;
            mark
        } else {
            Attempt::new(&record.primary, &record.nonce, Some(land))
        };
        let next = remote.mark(&record.mark, &attempt).await?;
        let holds = (gate.hold_labels)();
        let now = hub.clock().now();
        current.settled(gate.settings, &rules, &record.ask.repo, now, &holds)?;
        // One delivered since the tail read is known, though the documents do
        // not show it yet.
        ensure!(!(gate.news)(), "news of the change during the last checks");
        self.push(remote, &record, &next).await
    }

    /// Recovery compares the entire accepted mark. Save the exact one under
    /// the lease before the only possible push of it.
    async fn save_mark(&mut self, record: &Record) -> Result<()> {
        record.validate(&self.repo)?;
        let mut kept = self.kept.clone();
        kept.attempt = Some(record.clone());
        self.save(kept).await?;
        self.refresh().await
    }

    /// Whether another attempt can follow the last one on this primary. One that is
    /// over binds none to its identity, which `renew` replaces (#4297). A backup need
    /// not have its mark then.
    async fn follows(&self, remote: &Remotes, primary: &str) -> Result<()> {
        let Some(old) = &self.kept.attempt else {
            return Ok(());
        };
        let bound = match old.primary == primary {
            true => remote.bound(&old.mark).await.map(drop),
            false if old.outstanding() => Err(anyhow::anyhow!(OTHER_PRIMARY)),
            false => Ok(()),
        };
        Ok(bound.map_err(|e| self.stuck(&e, primary))?)
    }

    /// Neither the mark nor the merge is the last attempt's.
    fn unspent(&self, staged: &Staged, mark: &str, primary: &str) -> Result<()> {
        let Some(old) = &self.kept.attempt else {
            return Ok(());
        };
        let landed = old.state == State::Finished && old.staged.merge == staged.merge;
        let why = match (old.mark == mark, landed) {
            (true, _) => "spent mark",
            (_, true) => "already landed",
            _ => return Ok(()),
        };
        Err(self.stuck(&anyhow::anyhow!(why), primary).into())
    }

    /// The one push of an override (#4306). It sets the evidence aside and nothing
    /// else: the receiver, the head, the base, the visit and the mark are checked as
    /// in [Self::dispatch], and it is settled in the same way. `ask` names the
    /// override's request, and `answered` the receiver and the visit. `allowed` is asked
    /// last before the push. An attempt that stops before its push is saved as missed:
    /// with nothing on its way there is nothing to fence, so no mark moves for it. Where
    /// that cannot be saved, it is settled as one that may have been pushed.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_over(
        &mut self,
        remote: &Remotes,
        ask: LandAsk,
        staged: Staged,
        mark: String,
        answered: (&str, &str),
        over: Over,
        allowed: &Allowed<'_>,
    ) -> Result<()> {
        ensure!(!self.outstanding(), UNSETTLED);
        ensure!(self.train_gate().is_none(), "a train still owns the gate");
        self.sent = Sent::No;
        let (receiver, visit) = answered;
        let primary = remote.identity().await?;
        ensure!(receiver == primary, OTHER_PRIMARY);
        self.follows(remote, &primary).await?;
        self.unspent(&staged, &mark, &primary)?;
        let nonce = override_nonce(&ask.request);
        let record = Record {
            ask,
            staged,
            primary,
            mark,
            nonce,
            unit: GateUnit {
                unit: crate::plan::REPOSITORY.into(),
                platforms: Vec::new(),
            },
            proofs: Vec::new(),
            read: None,
            review: Judgement {
                judged: None,
                revision: None,
                outcome: Outcome::Unreadable("set aside by an override".into()),
            },
            over: Some(over),
            train: None,
            scoped: None,
            state: State::Dispatched,
        };
        record.validate(&self.repo)?;
        self.refresh().await?;
        let mut kept = self.kept.clone();
        kept.attempt = Some(record.clone());
        self.save(kept).await?;
        let next = async {
            remote.ready(&record.staged, &record.mark).await?;
            let land = Land {
                repo: None,
                issue: None,
                pr: record.staged.pr,
                base: record.staged.main.clone(),
                head: record.staged.head.clone(),
                visit: visit.into(),
                by: By::Override,
                evidence: None,
            };
            let attempt = Attempt::new(&record.primary, &record.nonce, Some(land));
            let next = remote.mark(&record.mark, &attempt).await?;
            self.refresh().await?;
            allowed()?;
            Ok::<_, anyhow::Error>(next)
        }
        .await;
        match next {
            Ok(next) => self.push(remote, &record, &next).await,
            // Nothing can be saved now. The next holder settles it.
            Err(e) if e.is::<LeaseError>() || e.is::<HubError>() => Err(e),
            Err(e) => {
                let mut kept = self.kept.clone();
                kept.attempt = Some(Record {
                    state: State::Missed,
                    ..record
                });
                self.save(kept).await?;
                Err(e)
            }
        }
    }

    /// Push an attempt that is saved, once.
    async fn push(&mut self, remote: &Remotes, record: &Record, next: &str) -> Result<()> {
        // After the blocking settings read and immediately before the push.
        // A former holder stops here even before a successor advances the mark.
        self.require_held()?;
        self.sent = Sent::Pending;
        let mut movement = record.staged.clone();
        if let Some(train) = &record.train {
            movement.main.clone_from(&train.attempt.land.base);
        }
        let pushed = remote.land(&movement, &record.mark, next).await?;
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
        let message = match &refusal {
            Some(refusal) => {
                let mut message = format!(
                    "the forge refused attempt {}: {}",
                    record.nonce, refusal.reason
                );
                if let Some(hub) = &refusal.hub {
                    message.push_str(&format!(
                        " ({} {} at {}, after {})",
                        hub.stream, hub.subject, hub.found, hub.after
                    ));
                }
                message
            }
            None => format!(
                "the push of attempt {} failed, no reason given",
                record.nonce
            ),
        };
        self.sent = Sent::Yes(refusal);
        Err(PushRefused(message).into())
    }

    /// Only after Git settlement. A new judgement checks the current
    /// head and all needs again even when Forge supplied no detail.
    pub(crate) async fn flow_retry(&self) -> Option<&'static str> {
        let record = self.record()?;
        let train = &record.train.as_ref()?.attempt;
        if train.v != 5 {
            return None;
        }
        let Sent::Yes(Some(refusal)) = &self.sent else {
            return Some("wait, then judge again");
        };
        let revision = crate::review_policy::PolicyDoc::current_revision(self.hub.as_ref()).await;
        let now = self.hub.clock().now();
        let expired = record
            .prefix()
            .map(|m| &m.review)
            .chain([&record.review])
            .filter_map(|r| r.judged.as_ref()?.get("exceptions")?.as_array())
            .flatten()
            .filter_map(|e| hgl_ai_kit::clock::parse_stamp(e["until"].as_str()?))
            .any(|end| now >= end);
        let changed = expired || revision.is_ok_and(|rev| rev != train.land.rules_rev);
        Some(refusal.action(changed, self.train_refusals() > 1))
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
                let landed = record.resolve(remote).await?;
                let mut kept = self.kept.clone();
                let outcome = match landed {
                    true => Some(Fate::Landed),
                    false => self.missed(),
                };
                if let Some(outcome) = outcome {
                    let first = self.count_first;
                    kept.counted.add(&record.nonce, outcome, first);
                }
                if landed {
                    record.state = State::Landed;
                } else {
                    if record.over.is_none()
                        && (kept.train_gate.is_some() || record.gate_free())
                        && matches!(self.sent, Sent::Yes(_))
                    {
                        kept.train_refusals = kept.train_refusals.saturating_add(1);
                    }
                    // A fenced miss settles the push only. Retain the passed
                    // group and its jobs until the next look revalidates them.
                    if record.over.is_none() {
                        if kept.untold.as_ref() == Some(&record.ask.request) {
                            // The fence made the miss final, so this holds also if the save
                            // after it fails. It is stated once the miss is saved.
                            owe(self.hub.as_ref(), &self.repo, &record.ask, true).await?;
                            self.owes = true;
                        }
                        kept.queue.settle(&record.ask, false)?;
                    }
                    record.state = State::Missed;
                }
                kept.attempt = Some(record);
                self.save(kept).await?;
            }
            State::Landed => {
                record
                    .verify_landed(remote, &self.kept, self.hub.as_ref())
                    .await?;
                self.refresh().await?;
            }
            State::Missed | State::Finished => return Ok(None),
        }
        Ok(self.record().filter(|r| r.state == State::Landed))
    }

    #[cfg(test)]
    pub(crate) async fn confirmed_tip(&mut self, tip: &str, ask: &LandAsk) -> Result<()> {
        let mut kept = self.kept.clone();
        let active = kept.queue.begin(ask)?;
        kept.settle_tip(tip, &active)?;
        self.save(kept).await
    }

    pub async fn finish(&mut self, remote: &Remotes) -> Result<()> {
        let mut record = self
            .recover(remote)
            .await?
            .context("no landed record to finish")?
            .clone();
        for event in record.events()? {
            state_once(self.hub.as_ref(), event).await?;
        }
        for ask in record.asks() {
            self.end_fences(ask.pr).await?;
            if !self.owes {
                continue;
            }
            // Before the save: until then a restart does all this again.
            let (hub, repo) = (self.hub.clone(), self.repo.clone());
            let asks = self.queue().asks().iter().chain([ask]);
            let same = asks.filter(|a| a.pr == ask.pr && a.head == ask.head);
            let requests: Vec<_> = same.map(|a| a.request.clone()).collect();
            let landed = (ask.pr, ask.head.as_str());
            let queue = self.queue().clone();
            let asked = |id: &str| queue.asked(id);
            self.while_held(end_owed(hub.as_ref(), &repo, landed, &requests, asked))
                .await?;
        }
        let mut kept = self.kept.clone();
        if let Some(over) = &record.over {
            // An ask for this head has what it asked for. One whose refusal is still to
            // be stated ends by that.
            let refusing = self.refusing().map(|a| a.request.as_str());
            kept.queue.landed(record.ask.pr, &record.ask.head, refusing);
            let landed = Ended::Landed(Merged {
                merge: record.staged.merge.clone(),
                previous_main: record.staged.main.clone(),
                unmet: over.unmet.clone(),
            });
            self.end(&mut kept, &record.ask.request, landed).await?;
        } else {
            if record.train.is_some() {
                for member in record.prefix() {
                    kept.queue.landed(member.ask.pr, &member.ask.head, None);
                }
                record.archive_overlaps(self.hub.as_ref()).await?;
            }
            kept.settle_tip(&record.staged.merge, &record.ask)?;
            if record.train.as_ref().is_some_and(|train| !train.stack) {
                let open: BTreeSet<_> = kept.queue.asks().iter().map(|ask| &ask.request).collect();
                for member in &mut kept.train {
                    if open.contains(&member.request)
                        && let Some(waited) = &mut member.recipe_wait
                    {
                        *waited = waited.saturating_add(1);
                    }
                }
                let requests: BTreeSet<_> = kept
                    .train
                    .iter()
                    .filter(|member| open.contains(&member.request))
                    .map(|member| member.request.clone())
                    .collect();
                kept.train_wait = (!requests.is_empty()).then(|| TrainWait {
                    since: hgl_ai_kit::clock::whole_second_up(self.hub.clock().now()),
                    requests,
                });
            }
        }
        kept.fences.retain(|f| !record.asks().any(|a| a.pr == f.pr));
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
