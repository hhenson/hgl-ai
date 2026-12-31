//! One outstanding review, one independent architect request and one
//! send-back per PR.
//! Commit each intent under the pool revision before any external write.
use super::landing::{Ask, Asked};
use super::*;
use crate::{
    Bar, Candidate,
    again::Later,
    evt::{At, Origin},
    proof::{Checked, Named, Proofs, Withheld},
    redact::single_line,
    review::History,
    review_facts::{Carry, Fact as KnownFact, MainFact, Proof, ProofFact, Receipt},
    review_judge::{Outcome, alternatives_for, judge_held, misses_last},
    review_policy::PolicyDoc,
    tuning::Tuning,
    unrun::Limits,
};
use futures::future::BoxFuture;
use hgl_ai_kit::{About, Draft, Seat, Time};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::ops::ControlFlow;

mod ask_again;
mod commit;
mod contract_read;
mod dispute;
pub(super) mod failed;
mod landed;
mod moved;
mod one_more;
mod pin;
mod quota;
mod report;
mod rerun;
mod sendback;
pub(super) mod tested;
mod train;
mod unbuilt;
mod unserved;
pub(super) use commit::RefusedCommit;
pub(super) use failed::Failures;
pub(super) use landed::{Landed, Said};
pub(super) use one_more::{GONE, OneMore};
pub(super) use quota::Spent;
pub(super) use report::Report;
pub(super) use rerun::Rerun;
pub(super) use unbuilt::{RefusedBuilds, Unbuilt};
pub(super) use unserved::{HandBack, RefusedReady};

enum Delivery {
    Sent,
    Pending,
    /// No bind was made: why the bridge refused it, or nothing if its number
    /// was made void.
    Refused(String),
    /// The reviewer is no longer bound at the effort that its stage needs.
    /// Nothing was sent, and another pick is due.
    Superseded,
}

/// The kit refuses a request with this reason if it came after its time. Then
/// the bridge did not judge it, and a new one can still be taken.
const LATE: &str = "late: received after its until";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Routing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<Box<pin::Block>>,
    review: Option<Order>,
    // A landing problem can need attention while a reviewer is still due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alert: Option<Box<Order>>,
    // The last sent review displaced from the routing slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_review: Option<Box<Order>>,
    signoff: Option<Order>,
    // What this visit's author has to correct, or why nobody was told yet.
    // A finding still goes back when join did not require a review.
    #[serde(default)]
    sendback: Option<Order>,
    // Each Ready folded after its head was sent back, with that order, until
    // it opens a dispute or its wait is on record.
    #[serde(default)]
    repeated: Vec<(u64, String)>,
    // The EVT of each of these places, in the same order. Beside them, so that an
    // earlier version still reads the row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    repeated_in: Vec<Option<Origin>>,
    // The findings that the author disputes or has disputed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    disputes: Vec<dispute::Dispute>,
    // The allowance that a review, a dispute's answer or a takeover waits for
    // before it is asked for. Rows from before #4138 have it for a dispute.
    #[serde(
        default,
        alias = "dispute_short",
        skip_serializing_if = "Option::is_none"
    )]
    review_short: Option<Short>,
    waiting: Option<Waiting>,
    #[serde(default)]
    blocked: Option<(Revision, Intent)>,
    #[serde(default)]
    // Boxed, as `land` below.
    unbound: Option<Box<sendback::Unbound>>,
    #[serde(default)]
    // Boxed: a row lies on the stack of each step that loads it.
    pub(super) land: Option<Box<landing::Land>>,
    // The designer's read of the change, with what came of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<Box<contract_read::Read>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    architect_rounds: Option<Box<sendback::ArchitectRounds>>,
    // The review request whose turn ran out of allowance or failed, until one
    // is out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) quota: Option<quota::Unread>,
    // The operator's step past an open question to the owner (#4503).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pass: Option<Box<Pass>>,
    // The review of a change that has landed, which the release unit asks for
    // (#4638). While it stands, `review` is a request of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) landed: Option<Box<Landed>>,
    // The newest passing runs of the author's Ready builds, for the review
    // request (#7199).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) tested: Vec<crate::events::Tested>,
}

/// The first review or landing of a change that a question to the owner holds,
/// by the operator's step. Saved before anything goes out, and over once the
/// request is out.
#[derive(Serialize, Deserialize)]
pub(super) struct Pass {
    pub(super) asked: crate::events::AskedBy,
    /// The landing, and not the review.
    pub(super) land: bool,
    pub(super) pr: u64,
    pub(super) head: String,
    /// Why no review went out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) why: Option<String>,
}

impl Pass {
    /// A review that is still to go out, for the change of this order, whose
    /// bind came too late or was made void.
    fn review(asked: crate::events::AskedBy, i: &Intent) -> Box<Self> {
        Box::new(Self {
            asked,
            land: false,
            pr: i.pr,
            head: i.head.clone(),
            why: Some("the bind of its reviewer was not judged: ask once more".into()),
        })
    }

    pub(super) fn covers(&self, now: &crate::review::Visit) -> bool {
        self.pr == now.pr && self.head == now.head
    }
}

/// What the effort of a review's binding is judged by.
#[derive(Clone, Copy, PartialEq)]
enum Basis {
    /// A pick: the offer's own effort, unless this binding is in force already.
    Offer,
    /// A request that is out: only what the bridge acknowledged.
    Bound,
}

/// Routed in this order. A send-back goes before the reviews it retires.
#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Alert,
    Signoff,
    Sendback,
    Review,
}

impl Row {
    #[allow(clippy::too_many_arguments)]
    fn review_offer(
        &self,
        key: &str,
        worker: &Worker,
        binding: &Binding,
        rules: &Rules,
        snapshot: &Snapshot,
        basis: Basis,
        refuses: &mut dyn FnMut(&Receipt) -> Option<String>,
    ) -> Result<(), String> {
        let model = binding.model.as_deref().ok_or("no reviewer model")?;
        let family = rules.family(model)?;
        binding.account.as_ref().ok_or("no reviewer account")?;
        let effort = self.review_effort(worker, binding, family, snapshot, basis);
        let receipt = Self::prospective_receipt(key, model, family, effort);
        refuses(&receipt).map_or(Ok(()), Err)
    }

    fn review_effort(
        &self,
        worker: &Worker,
        binding: &Binding,
        family: &str,
        snapshot: &Snapshot,
        basis: Basis,
    ) -> KnownFact<String> {
        let history = snapshot.workers.get(worker).filter(|h| !h.cleared);
        let in_force = history.and_then(|h| h.current.as_ref()) == Some(binding);
        if basis == Basis::Bound || in_force {
            return self.proofs.effort(worker, binding, family, snapshot);
        }
        binding.effort.clone().map_or_else(
            || KnownFact::Unknown("the offer names no effort".into()),
            KnownFact::Known,
        )
    }

    fn prospective_receipt(
        key: &str,
        model: &str,
        family: &str,
        effort: KnownFact<String>,
    ) -> Receipt {
        Receipt {
            seq: u64::MAX,
            seat: key.into(),
            family: family.into(),
            model: model.into(),
            effort,
            runtime: KnownFact::Unknown("not recorded by receipt".into()),
            proof: ProofFact::Proven {
                kind: Proof::Bridge,
                note: None,
            },
            main: MainFact::Current,
            carry: Carry::Exact,
            verdict: "clean".into(),
        }
    }

    fn restore_review_proofs(&self, snapshot: &mut Snapshot) {
        self.proofs.restore(snapshot);
        // A retry competes for its own reservation, never against it.
        if let Some(order) = &self.routing.review
            && let Some((w, b)) = &order.intent.reviewer
            && snapshot.pending.get(w) == Some(b)
        {
            snapshot.pending.remove(w);
        }
    }
}

impl Routing {
    /// Keep a Ready at a head that this order has sent back.
    pub(super) fn repeat(&mut self, at: At, order: String) {
        // An earlier version can have changed the other list alone.
        self.repeated_in.resize(self.repeated.len(), None);
        self.repeated.push((at.seq, order));
        self.repeated_in.push(at.origin);
    }

    /// The places of the Readies that were kept.
    fn repeated_at(&self) -> Vec<At> {
        let known = self.repeated_in.len() == self.repeated.len();
        let at = |(n, (seq, _)): (usize, &(u64, String))| At {
            seq: *seq,
            origin: self.repeated_in.get(n).copied().flatten().filter(|_| known),
        };
        self.repeated.iter().enumerate().map(at).collect()
    }

    /// The Readies that were kept, with what each came after.
    fn take_repeated(&mut self) -> Vec<(At, String)> {
        let places = self.repeated_at();
        self.repeated_in.clear();
        let orders = std::mem::take(&mut self.repeated).into_iter();
        places.into_iter().zip(orders.map(|(_, id)| id)).collect()
    }

    /// Find the EVT of each place that an earlier version saved without it.
    pub(super) async fn date_orders(
        &mut self,
        hub: &dyn Hub,
        task: &Task,
        history: &History,
        proofs: &Proofs,
    ) -> Result<()> {
        // The review of a landed change rests on no Ready.
        let review = self.review.as_mut().filter(|_| self.landed.is_none());
        let read = self.read.as_mut().map(|r| r.order_mut());
        let orders = [
            review,
            self.last_review.as_deref_mut(),
            self.signoff.as_mut(),
            self.alert.as_deref_mut(),
            self.sendback.as_mut(),
            read,
        ];
        for order in orders.into_iter().flatten() {
            order.date(hub, task, history, proofs).await?;
        }
        if let Some(back) = &self.sendback {
            let mut origins = Vec::new();
            for at in self.repeated_at() {
                origins.push(match at.origin {
                    Some(origin) => Some(origin),
                    None => history.ready_origin(hub, &back.intent.head, at.seq).await?,
                });
            }
            self.repeated_in = origins;
        }
        if let Some(read) = &mut self.read {
            read.date(hub, task).await?;
        }
        for d in &mut self.disputes {
            d.date(hub, history, proofs).await?;
        }
        Ok(())
    }

    /// Whether a review or a takeover waits for a place on an account.
    pub(super) fn waits_for_room(&self) -> bool {
        let orders = [&self.review, &self.sendback].into_iter().flatten();
        orders.map(|o| o.intent.waits).any(|w| w == Some(For::Room))
    }

    fn slot(&mut self, slot: Slot) -> Option<&mut Order> {
        match slot {
            Slot::Alert => self.alert.as_deref_mut(),
            Slot::Signoff => self.signoff.as_mut(),
            Slot::Sendback => self.sendback.as_mut(),
            Slot::Review => self.review.as_mut(),
        }
    }

    fn set_slot(&mut self, slot: Slot, order: Option<Order>) {
        match slot {
            Slot::Alert => self.alert = order.map(Box::new),
            Slot::Signoff => self.signoff = order,
            Slot::Sendback => self.sendback = order,
            Slot::Review => self.review = order,
        }
    }

    /// Binds whose outcome is not on record, each with the decision that
    /// records it: a review's, and that of an implementor who takes over a
    /// pin update.
    pub(super) fn asked<'a>(&'a self, t: &'a Task) -> impl Iterator<Item = (Bind<'a>, Draft)> {
        let orders = [&self.review, &self.sendback].into_iter().flatten();
        orders
            .filter(|o| !o.sent)
            .filter_map(|o| Some((o.step()?, o.decision(t))))
    }

    /// Find the EVT of the turn that a reviewer's bind waits for.
    pub(super) async fn date_wait(&mut self, hub: &dyn Hub, saved: Option<Time>) -> Result<()> {
        match &mut self.waiting {
            Some(wait) => wait.date(hub, saved).await,
            None => Ok(()),
        }
    }

    /// A send-back whose note may be out with no decision that names it.
    pub(super) fn told(&self) -> Option<&Order> {
        self.sendback.as_ref().filter(|o| !o.sent && o.told_first())
    }

    pub(super) fn complete_turn(&mut self, m: &Message, at: At) {
        if self.waiting.as_ref().is_some_and(|w| w.completed(m, at)) {
            self.waiting = None;
            self.blocked = None;
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Intent {
    head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    pr: u64,
    action: String,
    recipient: Option<Seat>,
    reason: String,
    // Digest of an escalation's reason before its bound, which can change.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    whole: String,
    #[serde(default)]
    missing: Option<Missing>,
    // What a park waits for, if that ends with no person's help.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waits: Option<For>,
    // The worker this step binds or reuses: a reviewer, or the implementor
    // that takes over a pin update.
    reviewer: Option<(Worker, Binding)>,
    // Whether the stage takes a reviewer by its effort. None in a review that
    // an earlier version saved: it is not known there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    needs_effort: Option<bool>,
    // The rule behind a send-back, and the note's whole text. Later evidence
    // for the same head must not change a note that may already be out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    // The `main` that the head conflicts with, for a send-back's note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflict: Option<String>,
    // What that rests on, where the forge alone states it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clash: Option<Box<sendback::Clash>>,
    // The EVT place of the architect's objection that a send-back is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    objection: Option<u64>,
    // The same objection, told from any other at that place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    objected: Option<Named>,
    // The findings that a send-back's note is for. An earlier
    // version did not save them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    told_findings: Option<Vec<Named>>,
    // The EVT place of the designer's edits that a send-back has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edits: Option<u64>,
    // The note has less than the whole of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    excerpt: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    architect_whole: bool,
    // The note has none of its text, so no Ready can dispute it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    untold: bool,
    stamp: Option<Value>,
    answered: Option<u64>,
    // The author's words that go with a review request. A second Ready
    // at the head does not make another request of it, so no plan has them and
    // no comparison counts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    words: Option<String>,
    // The `main` before the landing, for the review of a landed change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Missing {
    rule: String,
    path: String,
    stage: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Order {
    id: String,
    trigger: u64,
    // The EVT of what it was made for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_origin: Option<Origin>,
    #[serde(default)]
    visit: u64,
    // The EVT that `visit` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    visit_origin: Option<Origin>,
    intent: Intent,
    revision: Revision,
    supersedes: Option<String>,
    bind: bool,
    sent: bool,
    // It repeats the request that it supersedes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    again: Option<ask_again::Again>,
    // The operator's step that asked for it past an open question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by: Option<Box<crate::events::AskedBy>>,
}

pub(crate) fn control(rules: &Rules, role: &str) -> Option<Seat> {
    let mut seats = rules
        .seat
        .iter()
        .filter(|s| s.role.as_deref() == Some(role));
    let name = seats.next()?.name.clone();
    seats.next().is_none().then_some(Seat::Control { name })
}

/// Why a review is escalated: as the bounds in force cut it, and whole.
struct Why {
    text: String,
    whole: String,
}

impl From<String> for Why {
    fn from(text: String) -> Self {
        Self {
            whole: text.clone(),
            text,
        }
    }
}

impl From<&str> for Why {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl Intent {
    fn new(c: &Candidate, action: &str, recipient: Option<Seat>, reason: String) -> Self {
        Self::at_head(&c.head, c.pr, action, recipient, reason)
    }

    fn at_head(head: &str, pr: u64, action: &str, recipient: Option<Seat>, reason: String) -> Self {
        Self {
            head: head.into(),
            branch: None,
            pr,
            action: action.into(),
            recipient,
            reason,
            whole: String::new(),
            missing: None,
            waits: None,
            reviewer: None,
            needs_effort: None,
            rule: None,
            text: None,
            conflict: None,
            clash: None,
            objection: None,
            objected: None,
            told_findings: None,
            edits: None,
            excerpt: false,
            architect_whole: false,
            untold: false,
            stamp: None,
            answered: None,
            words: None,
            base: None,
        }
    }
    /// A send-back still goes out when the corresponding proof is waived.
    fn allows_join(&self, join: &join::Join) -> bool {
        if (join.pull && self.edits.is_some()) || (join.merges && self.conflict.is_some()) {
            return false;
        }
        match self.rule.as_deref() {
            Some(sendback::FINDINGS) => {
                !join.findings
                    || (!join.sign
                        && self.objection.is_some()
                        && self.told_findings.as_ref().is_some_and(Vec::is_empty))
            }
            Some(contract_read::RULE) => !join.pull,
            Some("merge-conflict") => !join.merges,
            _ => false,
        }
    }

    /// Whether its note starts a turn. A refusal and a park start none.
    fn starts(&self) -> bool {
        !matches!(self.action.as_str(), "escalate" | "park")
    }
    /// As it was planned, before the author's words were read for it.
    fn planned(&self) -> Self {
        Self {
            words: None,
            ..self.clone()
        }
    }
    /// No worker can be picked. One that a place or an allowance alone would
    /// give is a wait, and any other is the controller's (#4138).
    fn refused(c: &Candidate, rules: &Rules, why: Refusal, max_bytes: usize) -> Self {
        let waits = why.wait();
        if waits.is_none() {
            if why.word() == Some(For::Family) {
                let reason = format!(
                    "Configure an independent review account or change which writer families the review rule allows. {}",
                    why.why
                );
                return Self {
                    waits: Some(For::Family),
                    ..Self::escalate(c, rules, reason.into(), max_bytes)
                };
            }
            return Self::escalate(c, rules, why.why.into(), max_bytes);
        }
        Self {
            waits,
            ..Self::new(c, "park", None, single_line(&why.why, max_bytes))
        }
    }
    fn escalate(c: &Candidate, rules: &Rules, why: Why, max_bytes: usize) -> Self {
        Self::alert_at(&c.head, c.pr, rules, why, max_bytes)
    }

    fn alert_at(head: &str, pr: u64, rules: &Rules, why: Why, max_bytes: usize) -> Self {
        Self {
            whole: format!("{:x}", Sha256::digest(&why.whole)),
            ..Self::at_head(
                head,
                pr,
                "escalate",
                control(rules, "controller"),
                single_line(&why.text, max_bytes),
            )
        }
    }
}

impl Order {
    /// The place of the event that it is made for.
    fn cause(&self) -> At {
        At::of(self.trigger, self.trigger_origin)
    }

    /// The place of the Ready that it rests on.
    fn visit(&self) -> At {
        At {
            seq: self.visit,
            origin: self.visit_origin,
        }
    }

    /// Find the EVT of its places if an earlier version saved it without them.
    async fn date(
        &mut self,
        hub: &dyn Hub,
        task: &Task,
        history: &History,
        proofs: &Proofs,
    ) -> Result<()> {
        let (pr, head) = (self.intent.pr, &self.intent.head);
        if self.visit_origin.is_none() && self.intent.rule.as_deref() != Some(pin::RULE) {
            self.visit_origin = history.ready_origin(hub, head, self.visit).await?;
        }
        if self.trigger_origin.is_none() {
            // Its own decision came right after what it was made for.
            self.trigger_origin = match hub.fetch(&self.id).await? {
                Some(m) => Some(Origin::read(hub, &m).await?),
                None => self.sent.then_some(Origin::GONE),
            };
        }
        if self.intent.objected.is_none()
            && let Some(at) = self.intent.objection
        {
            let said = proofs.said(pr, head, crate::proof::ARCHITECT, at);
            self.intent.objected = Some(said);
        }
        if self.intent.action == "sendback" && self.intent.told_findings.is_none() {
            // Its own text tells. The row has no finding yet that came since.
            let note = self.intent.text.as_deref().unwrap_or_default();
            self.intent.told_findings = Some(proofs.named_in(note, pr, head));
        }
        if let Some(clash) = &mut self.intent.clash {
            let base = self.intent.conflict.as_deref();
            clash.date(hub, task, history, base).await?;
        }
        Ok(())
    }

    fn matches(&self, want: &Intent, revision: Option<Revision>) -> bool {
        let old = &self.intent;
        match old.action.as_str() {
            "escalate" => (),
            // One wait per head for each word, whatever the text says now.
            "park" => {
                return old.action == want.action
                    && old.pr == want.pr
                    && old.head == want.head
                    && old.waits == want.waits
                    && old.missing == want.missing;
            }
            _ => {
                let mut old = old.planned();
                // An earlier version saved less of what the note is for.
                old.objected = old.objected.or_else(|| want.objected.clone());
                old.needs_effort = want.needs_effort;
                // The text says which findings those are.
                old.told_findings.clone_from(&want.told_findings);
                if let (Some(clash), Some(new)) = (&mut old.clash, &want.clash) {
                    clash.dated_as(new);
                }
                return old == *want;
            }
        }
        // The diagnostic may evolve as evidence arrives. Replay the
        // original decision and note until this missing step changes.
        (want.waits == Some(For::Family) || revision.is_none_or(|r| self.revision == r))
            && old.waits == want.waits
            && old.action == want.action
            && old.pr == want.pr
            && old.head == want.head
            && old.recipient == want.recipient
            && old.missing == want.missing
            && (old.missing.is_some() || old.whole == want.whole)
    }

    fn step(&self) -> Option<Bind<'_>> {
        let (worker, binding) = self.intent.reviewer.as_ref()?;
        self.bind.then(|| Bind {
            id: self.id.clone(),
            trigger: self.trigger,
            trigger_in: self.trigger_origin,
            worker,
            binding,
            life: None,
            over: false,
        })
    }
    fn about(&self, t: &Task) -> About {
        About {
            repo: Some(t.repo.clone()),
            issue: Some(t.issue),
            pr: (self.intent.pr != 0).then_some(self.intent.pr),
            head: Some(self.intent.head.clone()),
            ..Default::default()
        }
    }
    fn decision(&self, t: &Task) -> Draft {
        let i = &self.intent;
        let to = match &i.recipient {
            Some(Seat::Control { name } | Seat::Topic { name, .. }) => Some(name),
            _ => None,
        };
        let mut body = json!({"trigger":self.trigger,"action":i.action,"rule":i.rule.as_deref().unwrap_or("ready-review"),
            "to":to,"reason":format!("rules r{}: {}",self.revision.0,i.reason),"candidates":[],
            "state":if i.recipient.is_some()||i.action=="park"&&i.waits.is_some(){"applied"}else{"not-acted"}});
        // State reads what a task waits for from an applied decision alone.
        if i.action == "park"
            && let Some(word) = i.waits
        {
            body["for"] = json!(word);
        }
        if let Some((w, b)) = &i.reviewer {
            body["binding"] = json!(b);
            body["binding"]["worker"] = w.parts();
        }
        if let Some(old) = &self.supersedes {
            body["supersedes"] = json!(old)
        }
        if let Some(by) = &self.by {
            by.mark(&mut body);
            let reason = body["reason"].as_str().unwrap_or_default();
            body["reason"] = json!(format!("{reason}; {}: {}", by.who(), by.reason));
        }
        if let Some(again) = &self.again {
            again.mark(&mut body);
        }
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(&self.id)
            .about(self.about(t))
    }
    fn note(&self, t: &Task, notes: &dyn Notes) -> Option<Draft> {
        let i = &self.intent;
        if i.action == "forward" {
            let note = Draft::new("note.assign", json!({"text":i.text}));
            return Some(self.addressed(t, note));
        }
        if i.action == "sendback" {
            let mut body = json!({"text":i.text});
            if let Some(branch) = &i.branch {
                body["branch"] = json!(branch);
            }
            if let Some(base) = &i.conflict {
                body["conflict"] = json!({"base":base});
            }
            return Some(self.addressed(t, Draft::new("note.sendback", body)));
        }
        let title = match i.action.as_str() {
            "review" => "Review",
            "signoff" => "Sign off",
            "escalate" => "Review routing needs attention for",
            _ => return None,
        };
        let again = self.again.as_ref().map(ask_again::Again::text);
        let text = format!(
            "[coord] {title} {}#{} at {}. {}{}",
            t.repo,
            if i.pr == 0 { t.issue } else { i.pr },
            i.head,
            i.reason,
            again.unwrap_or_default()
        );
        let text = if i.action == "escalate" {
            bound_escalation(text, &self.id)
        } else {
            text
        };
        let mut body = json!({"text": text});
        if let Some(words) = &i.words
            && let Value::String(text) = &mut body["text"]
        {
            text.push('\n');
            text.push_str(words);
        }
        if let Some(stamp) = &i.stamp {
            body["review"] = stamp.clone()
        }
        if let Some(base) = &i.base {
            body["base"] = json!(base);
        }
        let note = match i.action.as_str() {
            "review" => Draft::new("note.review", body).v(2),
            "signoff" => Draft::new("note.signoff", body),
            _ => notes.escalation(body)?,
        };
        Some(self.addressed(t, note))
    }
    fn note_id(&self) -> String {
        format!("note-{}", self.id)
    }
    fn addressed(&self, t: &Task, note: Draft) -> Draft {
        note.id(self.note_id()).about(About {
            step: Some(self.id.clone()),
            ..self.about(t)
        })
    }
}

/// Bound the text of a routing `note.escalate.v1` to the contract limit,
/// naming the decision that holds the full reason when cut.
fn bound_escalation(text: String, decision_id: &str) -> String {
    if text.len() <= unserved::ESCALATION {
        return text;
    }
    let tail = format!("… (cut here; decision {decision_id} has the rest)");
    let room = unserved::ESCALATION.saturating_sub(tail.len());
    let mut end = text.len().min(room);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{tail}", &text[..end])
}

#[allow(clippy::too_many_arguments)]
fn plan_item(
    row: &Row,
    c: &Candidate,
    doc: &PolicyDoc,
    checked: &Checked<'_>,
    pool: &Pool<'_>,
    main: Option<&str>,
    tuning: Tuning,
    read: Option<&contract_read::Gate>,
    kept: Option<&Order>,
    // Set to whether the review asked for is the last of its path.
    last: &mut bool,
    waiting: &mut BTreeMap<String, BTreeSet<crate::allowance::Offered>>,
) -> Result<Option<Intent>, Why> {
    if checked.conflict {
        return Err("conflicting evidence for review request".into());
    }
    if !c.assessment.review_receipt {
        return Ok(None);
    }
    let held = contract_read::held(read, checked);
    let judged = |t: &Tuning| judge_held(Ok(doc), &checked.change, &checked.receipts, t, &held);
    let judgement = judged(&tuning);
    let Outcome::Stage {
        rule, path, stage, ..
    } = &judgement.outcome
    else {
        let whole = match &judgement.outcome {
            Outcome::Holds { .. } => return Ok(None),
            // It quotes nothing that a bound cuts, so do not search again.
            Outcome::SearchLimit { .. } => judgement.to_string(),
            _ => judged(&tuning.uncut()).to_string(),
        };
        return Err(Why {
            text: judgement.to_string(),
            whole,
        });
    };
    // The designer reads such a change before the last review is asked for.
    let unread = read.filter(|r| !r.open());
    if let Some(read) = unread
        && misses_last(doc, &judgement.outcome)
    {
        return Ok(read.reason(c, pool.rules, &tuning));
    }
    let mut waits = false;
    let mut stage_waits = BTreeMap::new();
    let mut allowance_wait = false;
    let mut plan = |kept: Option<&Order>| {
        alternatives_for(
            doc,
            &checked.change,
            &checked.receipts,
            &judgement,
            &held,
            |path, index, refuses| {
                let row_stage = &path.stage[index];
                if unread.is_some() && index + 1 == path.stage.len() {
                    waits |= kept.is_none();
                    return Err("waits for the designer's read".into());
                }
                let stage = &row_stage.id;
                // MainNeed::Any is independent of a baseline. For the other two
                // relations the lander has refused what the checkouts showed.
                if main.is_none()
                    && !checked.receipts.is_empty()
                    && row_stage.main != crate::review_policy::MainNeed::Any
                {
                    return Err("current main unknown".into());
                }
                let w = row.task.worker(&row_stage.role(index));
                let seat = w.seat();
                let key = seat.key()?;
                let is_last = index + 1 == path.stage.len();
                let needs_effort = doc.rows().is_ok_and(|p| p.needs_effort(row_stage));
                if let Some(order) = kept {
                    if let Some((worker, binding)) = &order.intent.reviewer
                        && *worker == w
                        && !(is_last
                            && read
                                .and_then(|r| r.through())
                                .is_some_and(|through| row.asked_by(through)))
                        && row
                            .review_offer(
                                &key,
                                &w,
                                binding,
                                pool.rules,
                                pool.snapshot,
                                Basis::Bound,
                                refuses,
                            )
                            .is_ok()
                    {
                        *last = is_last;
                        let mut ask = order.intent.planned();
                        ask.needs_effort = Some(needs_effort);
                        return Ok(Some(ask));
                    }
                    return Err("the outstanding review does not fit this stage".into());
                }
                let b = pool.pick_reviewer_waiting(
                    &w,
                    c.class.complexity,
                    &mut stage_waits,
                    &mut allowance_wait,
                    |b| {
                        let (rules, snapshot) = (pool.rules, pool.snapshot);
                        row.review_offer(&key, &w, b, rules, snapshot, Basis::Offer, refuses)
                    },
                )?;
                let mut reason = format!("rule {rule} path {} stage {stage}", path.id);
                let family = b.model.as_deref().map(|m| pool.rules.family(m));
                if let Some(Ok(family)) = family
                    && c.writers.contains(family)
                {
                    reason += &format!("; {family} also wrote the change, which this stage allows");
                }
                let mut ask = Intent::new(c, "review", Some(seat.clone()), reason);
                ask.answered = checked.latest(&seat, &c.head, &b);
                // An answer to a last review from before the designer's read can
                // come after the new request. It asks for no third one.
                *last = is_last;
                if *last && let Some(through) = read.and_then(|r| r.through()) {
                    ask.answered = ask.answered.filter(|request| *request > through);
                }
                ask.reviewer = Some((w, b));
                ask.needs_effort = Some(needs_effort);
                ask.stamp = Some(checked.stamp(&seat, c, &row.task));
                Ok(Some(ask))
            },
        )
    };
    // Check all paths for the outstanding review before picking a replacement.
    if let Some(order) = kept
        && let Ok(want) = plan(Some(order))
    {
        return Ok(want);
    }
    plan(None).or_else(|why| {
        if waits && let Some(read) = unread {
            return Ok(read.reason(c, pool.rules, &tuning));
        }
        let mut pass = Intent::refused(c, pool.rules, why, tuning.escalation_bytes);
        if allowance_wait && matches!(pass.waits, Some(For::Room | For::Allowance)) {
            for (role, offers) in stage_waits {
                waiting.entry(role).or_default().extend(offers);
            }
        }
        pass.missing = Some(Missing {
            rule: rule.clone(),
            path: path.clone(),
            stage: stage.clone(),
        });
        Ok(Some(pass))
    })
}

pub(super) fn main_key(repo: &str) -> Result<String> {
    Ok(format!(
        "doc.coordinator.main.{}",
        hgl_ai_kit::key_token(repo).map_err(anyhow::Error::msg)?
    ))
}

/// The newest `main` that a lander event named, and its place.
fn known_main(doc: &Value) -> Option<(At, &str)> {
    let known = doc.get("known").unwrap_or(doc);
    let created = serde_json::from_value(doc["created"].clone()).ok();
    let at = At {
        seq: known["at"].as_u64()?,
        origin: created.map(Origin::of),
    };
    Some((at, known["main"].as_str()?))
}

pub(super) async fn newest_main(hub: &dyn Hub, repo: &str) -> Result<Option<(At, String)>> {
    let doc = hub.doc_get(&main_key(repo)?).await?;
    let known = doc.as_ref().and_then(|d| known_main(&d.value));
    Ok(known.map(|(at, main)| (at, main.to_owned())))
}

pub(super) async fn published(
    hub: &dyn Hub,
    draft: &Draft,
    to: Option<&Seat>,
) -> Result<Option<u64>> {
    let Some(m) = hub
        .fetch(draft.id.as_deref().context("missing routing id")?)
        .await?
    else {
        return Ok(None);
    };
    ensure!(
        matches_draft(hub, &m, draft, to),
        "review routing id already used"
    );
    Ok(Some(m.place.seq))
}

pub(super) fn matches_draft(hub: &dyn Hub, m: &Message, draft: &Draft, to: Option<&Seat>) -> bool {
    draft.id.as_deref() == Some(m.env.id.as_str())
        && m.env.sender == hub.identity()
        && m.env.kind == draft.kind
        && m.env.v == draft.v
        && m.env.about == draft.about
        && to.is_none_or(|seat| m.env.recipient().as_ref() == Some(seat))
        && m.body == draft.body
}

/// Proof inputs shared by ordinary routing and controller repeat admission.
struct ReviewChecks<'a> {
    row: &'a Row,
    candidate: &'a Candidate,
    rules: &'a Rules,
    snapshot: &'a Snapshot,
    landing: &'a crate::LandingSettings,
    after: At,
    denied: At,
}

impl<'a> ReviewChecks<'a> {
    fn check(&self, main: Option<&str>, carry: Option<At>) -> Result<Checked<'a>, String> {
        self.row.proofs.check(
            &self.row.task,
            self.candidate,
            &self.row.review,
            (self.rules, self.snapshot),
            self.landing,
            main,
            carry,
            self.after,
        )
    }

    fn assumed_main(&self, main: Option<&str>) -> Option<String> {
        // Until a land ask names main, go by the newest review's checkout.
        // The lander still judges the ask against the real main (#3386).
        if main.is_some() {
            return None;
        }
        self.check(None, None).ok()?.checkout_main(self.denied)
    }

    fn carries(&self) -> [Option<At>; 2] {
        [None, Some(self.denied)]
    }
}

/// Collect the policy-eligible offers of each currently missing stage,
/// including alternatives. An empty entry prevents a generic mix claim.
pub(super) fn review_claim_offers(
    row: &Row,
    mut candidate: Candidate,
    snapshot: &Snapshot,
    (rules, landing, tuning): (&Rules, &crate::LandingSettings, Tuning),
    doc: &PolicyDoc,
    main: Option<&str>,
) -> BTreeMap<String, BTreeSet<crate::allowance::Offered>> {
    let visit = row.review.visit();
    candidate.writers.extend(row.routing.wrote(visit.as_ref()));
    let checks = ReviewChecks {
        row,
        candidate: &candidate,
        rules,
        snapshot,
        landing,
        after: row.routing.signoff_after(visit.as_ref()),
        denied: row.routing.denied(visit.as_ref()),
    };
    let assumed = checks.assumed_main(main);
    let main = main.or(assumed.as_deref());
    let mut offers = BTreeMap::new();
    let Ok(checked) = checks.check(main, None) else {
        return offers;
    };
    let read = contract_read::claim_gate(row, &candidate, rules, landing, &tuning);
    let held = contract_read::held(read.as_ref(), &checked);
    let judgement = judge_held(Ok(doc), &checked.change, &checked.receipts, &tuning, &held);
    let _: Result<(), Refusal> = alternatives_for(
        doc,
        &checked.change,
        &checked.receipts,
        &judgement,
        &held,
        |path, index, refuses| {
            let stage = &path.stage[index];
            let worker = row.task.worker(&stage.role(index));
            let eligible: &mut BTreeSet<_> = offers.entry(worker.role.clone()).or_default();
            let key = worker.seat().key()?;
            let last_unread =
                index + 1 == path.stage.len() && read.as_ref().is_some_and(|g| !g.open());
            let needs_main = main.is_none()
                && !checked.receipts.is_empty()
                && stage.main != crate::review_policy::MainNeed::Any;
            if !checked.conflict && !last_unread && !needs_main {
                for offer in rules.offers(&worker, candidate.class.complexity) {
                    for login in &offer.accounts {
                        let Some(account) = rules.accounts.get(login) else {
                            continue;
                        };
                        let binding = Binding {
                            number: 0,
                            host: account.host.clone(),
                            account: Some(login.clone()),
                            model: Some(offer.model.clone()),
                            effort: offer.effort.clone(),
                        };
                        if row
                            .review_offer(
                                &key,
                                &worker,
                                &binding,
                                rules,
                                snapshot,
                                Basis::Offer,
                                refuses,
                            )
                            .is_ok()
                        {
                            eligible.insert(crate::allowance::Offered {
                                account: login.clone(),
                                model: offer.model.clone(),
                            });
                        }
                    }
                }
            }
            // Visit every path so an eligible alternative can still reserve.
            Err(Refusal::plain("collect review offers"))
        },
    );
    offers
}

/// Validate a landing before even staging a PR without a known task.
/// Publish its tip and remaining members together once the task agrees.
pub(super) struct MainWrite {
    repo: String,
    key: String,
    revision: Option<Revision>,
    before_pool: Option<Value>,
    after_pool: Option<Value>,
    /// Clear the pending pass only after routing succeeds, also on redelivery.
    after_reviews: Option<Value>,
}

impl MainWrite {
    pub(super) async fn prepare(hub: &dyn Hub, m: &Message, fact: &Fact) -> Result<Option<Self>> {
        let repo = m
            .env
            .about
            .as_ref()
            .and_then(|a| a.repo.as_ref())
            .context("missing lander repository")?;
        let mut write = Self {
            repo: repo.clone(),
            key: main_key(repo)?,
            revision: None,
            before_pool: None,
            after_pool: None,
            after_reviews: None,
        };
        let old = hub.doc_get(&write.key).await?;
        write.revision = old.as_ref().map(|doc| doc.revision);
        // An unskip restores the old place even after EVT is remade.
        // Recover its task, but never order today's main by that place.
        let created = hub.stream_state("evt.forge.pr").await?.created;
        let current = crate::evt::holds(hub, m, created).await?;
        // Check every landing against the live chain, including a
        // restored delivery that cannot advance either watermark.
        let saved = old.as_ref().map(|doc| &doc.value).filter(|value| {
            value
                .get("created")
                .is_none_or(|made| *made == json!(created))
        });
        let mut value = saved.cloned().unwrap_or_else(|| json!({}));
        if current {
            value["created"] = json!(created);
            let main = if matches!(fact, Fact::Landed(_)) {
                &m.body["merge"]["resulting_main"]
            } else {
                &m.body["main"]
            };
            let new = json!({"at":m.place.seq,"main":main});
            if saved.is_none() || value["at"].as_u64().context("bad main place")? < m.place.seq {
                value["at"] = new["at"].clone();
                value["main"] = main.clone();
            }
            // An event that could not read main hides no earlier move.
            let known = saved.and_then(known_main);
            if main.is_string() && known.is_none_or(|(at, _)| at.seq < m.place.seq) {
                value["known"] = new;
            } else if let Some((at, main)) = known {
                value["known"] = json!({"at":at.seq,"main":main});
            }
        }
        if current && matches!(fact, Fact::Lander(_)) {
            // A newer place alone matters for ordering, but only a different
            // tip (including losing sight of it) can affect other PRs.
            if saved.is_none_or(|old| {
                old["main"] != value["main"]
                    || known_main(old).map(|(_, tip)| tip) != known_main(&value).map(|(_, tip)| tip)
            }) {
                value["reviews_due"] = json!(true);
            }
            if value["reviews_due"] == true {
                let mut done = value.clone();
                done.as_object_mut().unwrap().remove("reviews_due");
                write.after_reviews = Some(done);
            }
        }
        if let Fact::Landed(l) = fact {
            let stream = current.then_some(created);
            match Box::pin(train::advance(hub, &mut value, m, l, stream)).await? {
                train::Advance::Refuse => return Ok(None),
                train::Advance::Save => (),
                train::Advance::Retire(retired) => write.after_pool = Some(retired),
            }
        }
        if current && saved != Some(&value) {
            write.before_pool = Some(value);
        }
        Ok(Some(write))
    }

    pub(super) async fn save(&mut self, hub: &dyn Hub) -> Result<()> {
        if let Some(value) = self.before_pool.take() {
            self.revision = Some(match self.revision {
                None => hub.doc_create(&self.key, value).await?,
                Some(rev) => hub.doc_update(&self.key, value, rev).await?,
            });
        }
        Ok(())
    }

    pub(super) fn reviews_due(&self) -> bool {
        self.after_reviews.is_some()
    }

    pub(super) async fn reviewed(self, hub: &dyn Hub) -> Result<()> {
        if let Some(value) = self.after_reviews {
            hub.doc_update(
                &self.key,
                value,
                self.revision.context("missing main revision")?,
            )
            .await?;
        }
        Ok(())
    }

    /// A concurrent main write forces a retry from its newer snapshot.
    pub(super) async fn finish(&mut self, hub: &dyn Hub) -> Result<&str> {
        if let Some(value) = self.after_pool.take() {
            let revision = self.revision.context("missing train revision")?;
            hub.doc_update(&self.key, value, revision).await?;
        }
        Ok(&self.repo)
    }
}

impl Handling<'_> {
    /// A proof after its sender's revocation cutoff counts once EVT shows
    /// no earlier copy of its original at or below the cutoff. All of those
    /// places precede the proof, so they can be read now, whether or not
    /// this unit was given them. A place that EVT no longer holds leaves
    /// the proof without credit, and one decision says so.
    async fn prove(&self, hub: &dyn Hub, task: &Task, j: &mut Journal) -> Result<bool> {
        let tuning = self.tuning.get();
        let mut changed = false;
        loop {
            let unproved = j.row.proofs.unproved(&self.landing);
            let Some(next) = unproved.iter().find(|u| u.gap.is_none()) else {
                for u in unproved {
                    if let Some(gap) = u.gap
                        && j.row.proofs.report(&u.id)
                    {
                        crate::wake::unproved(hub, task, u.seq, u.cutoff, gap).await?;
                        changed = true;
                    }
                }
                return Ok(changed);
            };
            let mut found = Vec::new();
            let today = Origin::today(hub).await?;
            let gap = if next.evt.is_some_and(|evt| evt.same_evt(&today)) {
                crate::evt::read_history(hub, next.read, next.cutoff, tuning.history_reads, |m| {
                    if let Ok(Fact::Receipt(t, seen)) = fact(&m)
                        && t == *task
                    {
                        found.push((m, *seen));
                    }
                })
                .await?
            } else {
                // That EVT has gone, with what was not read by then.
                Some(next.read + 1)
            };
            // They are judged at once, so they need their EVT now.
            let mut dated = Vec::new();
            for (m, mut seen) in found {
                seen.origin = Some(crate::evt::Origin::read(hub, &m).await?);
                dated.push((m.env.id, seen));
            }
            // An EVT that was made meanwhile can have given any of these places.
            if !Origin::today(hub).await?.same_evt(&today) {
                continue;
            }
            j.row.proofs.folded(
                (next.from, next.evt),
                next.cutoff,
                gap,
                dated,
                tuning.round_evidence_bytes,
            );
            changed = true;
        }
    }

    /// The settings serve the repository again, or for the first time. Judge
    /// the change that came or moved meanwhile, which can have no event of its
    /// own any more.
    async fn resume_served(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        if !j.row.followed {
            return Ok(());
        }
        self.judge_anew(hub, j, rev, trigger, "served", true)
            .await?;
        j.row.followed = false;
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(())
    }

    /// The landing settings can raise the tier of a change that is Ready already.
    /// The forge sets its label by the decision alone, so that goes out anew.
    async fn tell_tier(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        self.judge_anew(hub, j, rev, trigger, "tier", false).await
    }

    /// Judge the change by the settings of now where they give it another tier, and
    /// publish that. With `moved`, judge it once for this trigger in any case. `why`
    /// names the reason in the step's scope.
    async fn judge_anew(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
        why: &str,
        moved: bool,
    ) -> Result<()> {
        let row = &*j.row;
        if row.work.ended || row.closing.replay.is_some() || !row.review.active() {
            return Ok(());
        }
        let scope = Some(format!("{why}-{}", crate::review::scope(&row.task)));
        let step = row.review.step.as_ref();
        let saved = step.is_some_and(|s| s.scope == scope);
        let made = saved && step.is_some_and(|s| s.trigger == trigger);
        // A stop can have come between the save and the publication. What is owed
        // goes out by any trigger, before the rules are read.
        let mut at = Some(*rev);
        if saved {
            self.publish_owed(hub, j, &mut at).await?;
        }
        let rules = rules(hub).await?;
        let row = &*j.row;
        let retiered = row.review.retiered(&row.task, &rules, &self.landing);
        if !retiered && (!moved || made) {
            *rev = at.unwrap_or(*rev);
            return Ok(());
        }
        // The new step names the one that it supersedes, so that has to be out too.
        if !saved {
            self.publish_owed(hub, j, &mut at).await?;
        }
        // Each refresh that changes the step gives it an ID of its own, also for the
        // same trigger.
        let row = &mut *j.row;
        row.review
            .refresh(&row.task, trigger, scope, &rules, &self.landing);
        *rev = j.save(hub, at).await?;
        Self::publish_review(hub, &j.row).await
    }

    pub(super) async fn route(&self, hub: &dyn Hub, task: &Task, trigger: u64) -> Result<()> {
        let routed = async {
            loop {
                if let ControlFlow::Break(later) = self.boxed_routed(hub, task, trigger).await? {
                    return Ok(later);
                }
            }
        };
        let later = match Box::pin(routed).await {
            Ok(later) => later,
            // What was asked is saved. The rest of the route follows once the
            // bind has an outcome.
            Err(e) => return self.bind_later(hub, task, trigger, e).await,
        };
        crate::again::set(&crate::again::LAND, hub, task, trigger, later).await?;
        self.bind_over(hub, task).await
    }

    /// Look whether a question to the owner holds the task now.
    pub(super) async fn see_held(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        let told = j.row.questions.clone();
        j.row.held = Box::pin(self.hold(hub, &mut j.row, trigger, false)).await?;
        j.held_by = Some(self.reading.began());
        if j.row.questions != told {
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// The same, for a step whose next write is new work: an older reading does not
    /// say that nothing holds the task.
    pub(super) async fn held_now(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<bool> {
        if !j.row.held && !j.held_fresh() {
            self.reading.end();
            self.see_held(hub, j, rev, trigger).await?;
        }
        Ok(j.row.held)
    }

    /// [`Self::routed`] on the heap, as [`boxed`] does it.
    fn boxed_routed<'b>(
        &'b self,
        hub: &'b dyn Hub,
        task: &'b Task,
        trigger: u64,
    ) -> BoxFuture<'b, Result<ControlFlow<Option<Later>>>> {
        Box::pin(self.routed(hub, task, trigger))
    }

    /// Gives when to try the land ask again, if it waits for the lander, or that
    /// the task has to be judged once more.
    async fn routed(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
    ) -> Result<ControlFlow<Option<Later>>> {
        let tuning = self.tuning.get();
        let (mut j, rev) =
            Journal::load(hub, &self.reading, task, None, tuning.history_reads).await?;
        let mut rev = rev.context("missing task pool")?;
        if let Some(aside) = &j.row.review.writer_aside
            && !aside.published
        {
            let decision = aside.decision(task);
            if published(hub, &decision, None).await?.is_none() {
                hub.publish(decision).await?;
            }
            let mut saved = Some(rev);
            boxed(|| self.publish_owed(hub, &mut j, &mut saved)).await?;
            if let Some(aside) = &mut j.row.review.writer_aside {
                aside.published = true;
            }
            rev = j.save(hub, saved).await?;
        }
        j.row.forge_conflicts = tuning.forge_conflicts == 1;
        boxed(|| self.judge_kept(hub, &mut j, &mut rev)).await?;
        // A repeated request takes its place before anything is judged by it.
        rev = boxed(|| self.finish_review(hub, &mut j, rev, trigger)).await?;
        boxed(|| self.see_held(hub, &mut j, &mut rev, trigger)).await?;
        // The NOTE write can have succeeded just before a lost reply or
        // failed pool save. Recover its request even when today's policy
        // would choose a different reviewer, or the PR has moved on.
        let recovered = if let Some(order) = &mut j.row.routing.review
            && !order.sent
            && let Some((w, b)) = &order.intent.reviewer
            && let Some(to) = &order.intent.recipient
            && published(hub, &order.decision(task), None).await?.is_some()
            && let Some(note) = order.note(task, self.notes.as_ref())
            && let Some(seq) = published(hub, &note, Some(to)).await?
        {
            j.row
                .proofs
                .sent(seq, order.cause(), &order.intent.head, order.visit(), w, b);
            order.sent = true;
            true
        } else {
            false
        };
        if j.row.routing.retire_review_retry() || recovered {
            rev = j.save(hub, Some(rev)).await?;
        }
        if let Some(order) = &mut j.row.routing.signoff
            && !order.sent
            && order.intent.action == "signoff"
            && let Some(to) = &order.intent.recipient
            && published(hub, &order.decision(task), None).await?.is_some()
            && let Some(note) = order.note(task, self.notes.as_ref())
            && let Some(seq) = published(hub, &note, Some(to)).await?
        {
            j.row.proofs.requested(seq, order.cause());
            order.sent = true;
            rev = j.save(hub, Some(rev)).await?;
        }
        // The recovered request bounds the history its answer needs. Read it
        // before parking, since EVT can expire those places before the wake.
        if boxed(|| self.prove(hub, task, &mut j)).await? {
            rev = j.save(hub, Some(rev)).await?;
        }
        let pin_check = boxed(|| j.row.recheck_pin(hub, &tuning)).await?;
        if matches!(pin_check, pin::Recheck::Removed) {
            rev = j.save(hub, Some(rev)).await?;
        }
        boxed(|| self.settle(hub, &mut j, &mut rev)).await?;
        boxed(|| self.settle_read(hub, &mut j, &mut rev)).await?;
        boxed(|| self.hand_back(hub, &mut j, &mut rev, trigger)).await?;
        boxed(|| self.run_again(hub, &mut j, &mut rev, trigger)).await?;
        boxed(|| self.fail_over(hub, &mut j, &mut rev, trigger)).await?;
        boxed(|| self.tell_unbuilt(hub, &mut j, &mut rev, trigger)).await?;
        boxed(|| self.tell_controller(hub, &mut j, &mut rev)).await?;
        if self.landing.followed(&task.repo) {
            // What went out is settled above. Nothing new does, and nothing
            // wakes the task for it.
            if !j.row.followed && !j.row.work.ended {
                j.row.followed = true;
                j.save(hub, Some(rev)).await?;
            }
            crate::wake::set(hub, task, On::Timeline, None).await?;
            crate::wake::set(hub, task, On::Task, j.row.awaits).await?;
            allowance::set(hub, task, None).await?;
            return Ok(ControlFlow::Break(None));
        }
        boxed(|| self.resume_served(hub, &mut j, &mut rev, trigger)).await?;
        boxed(|| self.tell_tier(hub, &mut j, &mut rev, trigger)).await?;
        // A Ready that can dispute the send-back is kept until its change is
        // judged below. Any other waits for a new head. Say so once for each,
        // so that none vanishes.
        let mut later = j.row.routing.take_repeated();
        // One after a failed gate alone ends its send-back below (#6624).
        let kept = later.len();
        later.retain(|(ready, order)| !j.row.ends_for_gate(*ready, order));
        if later.len() < kept {
            rev = j.save(hub, Some(rev)).await?;
        }
        let (kept, waits): (Vec<_>, Vec<_>) = later
            .into_iter()
            .partition(|(_, order)| j.row.disputable(order));
        for (ready, order) in kept {
            j.row.routing.repeat(ready, order);
        }
        if !waits.is_empty() {
            for (ready, order) in &waits {
                crate::wake::sent_back(hub, task, ready.seq, order).await?;
            }
            rev = j.save(hub, Some(rev)).await?;
        }
        boxed(|| self.show_drop(hub, &j.row)).await?;
        // Persist what the row waits for before this delivery is done.
        let wait = (j.row.review.step.is_some() && !j.row.work.ended)
            .then(|| j.row.review.writers.waiting_for())
            .flatten();
        crate::wake::set(hub, task, On::Timeline, wait).await?;
        crate::wake::set(hub, task, On::Task, j.row.awaits).await?;
        allowance::set(hub, task, j.row.waits_for_usage()).await?;
        // Nothing else goes out for the task while a landed change is read.
        if boxed(|| self.landed_step(hub, &mut j, &mut rev, trigger)).await? {
            return Ok(ControlFlow::Break(None));
        }
        // A parked row makes no new order until the wake.
        if wait.is_some()
            || matches!(pin_check, pin::Recheck::WaitForEnd)
            || (j.row.review.step.is_none() && j.row.pin_block().is_none())
        {
            return Ok(ControlFlow::Break(None));
        }
        // Nothing new goes out while a question to the owner is open, but for
        // the review or the landing that the operator's step asks for.
        let held = j.row.held;
        let now = j.row.review.visit();
        let lands = j.row.routing.lands_by_step(now.as_ref());
        let passes = held && (lands || j.row.routing.reviews_by_step(now.as_ref()));
        if !passes && j.row.routing.pass.take().is_some() {
            rev = j.save(hub, Some(rev)).await?;
        }
        let rules_doc = hub.doc_get(RULES).await?.context("missing rules")?;
        let rules: Rules = serde_json::from_value(rules_doc.value.clone())?;
        if held && !passes && rules.flow.is_null() && rules.waivers.is_null() {
            return Ok(ControlFlow::Break(None));
        }
        if rules.uses_labels() {
            let at = j.row.label_place(hub).await?;
            if !self.reading.task_docs(hub).await?.caught_up(task, at) {
                let due = at.seq.max(j.row.awaits.unwrap_or_default());
                // This wait schedules routing, not an offer of room to an
                // already staffed task. Such an offer would clear the wait.
                j.row.awaits = Some(due);
                j.save(hub, Some(rev)).await?;
                crate::wake::set(hub, task, On::Task, Some(due)).await?;
                return Ok(ControlFlow::Break(None));
            }
        }
        let mut candidate = j
            .row
            .review
            .current(task, &rules, &self.landing)
            .and_then(|s| s.choice.ok())
            .filter(|_| !j.row.work.ended);
        let stuck = (candidate.is_none() && !j.row.work.ended && j.row.forge_conflicts)
            .then(|| j.row.review.stuck(task, &rules))
            .flatten();
        let blocked = j.row.pin_block().map(|p| p.at);
        if blocked.is_some() {
            candidate = None;
        }
        let ready = candidate.as_ref().or(stuck.as_ref());
        let ready_at = blocked.or_else(|| ready.map(|c| j.row.review.ready_place(task, &rules, c)));
        let visit = j.row.review.visit();
        let reads = candidate.is_none() && j.row.review.awaits_read();
        let mut signoff = None;
        let mut review = None;
        let mut keep_review = false;
        let mut sendback = boxed(|| self.standing(hub, &j.row)).await?;
        // The head merges after all, so the change goes on as it is.
        sendback = sendback.filter(|back| !j.row.withdrawn(back));
        // The author said that the gate failed for another fault.
        let elsewhere = j.row.gate_again(ready_at.unwrap_or_default());
        let for_gate = j.row.routing.sendback.as_ref();
        if elsewhere && for_gate.is_some_and(|o| j.row.for_gate(o)) {
            sendback = None;
        }
        let mut snapshot = Snapshot::default();
        let mut evidence = None;
        // The review that was asked for went out before the designer's read,
        // and cannot stand for the last one that is due now.
        let mut early = false;
        // What usage holds back, while a request waits that ran out of it.
        let mut spent = BTreeSet::new();
        let mut waiting_offers = BTreeMap::new();
        // The Ready for this review, including the first round.
        let mut said_at = At::default();
        // The objection that a new sign-off request names, and the Ready that
        // disputes it.
        let mut contested = None;
        let mut signed_pr = None;
        let main = hub.doc_get(&main_key(&task.repo)?).await?;
        let pending = main.as_ref().filter(|d| d.value.get("train").is_some());
        let known = main.as_ref().and_then(|d| known_main(&d.value));
        let main = main.as_ref().and_then(|d| d.value["main"].as_str());
        // Read the queue even without a step, as before the signoff (#3389).
        let mut newer = None;
        if let Some(now) = &visit {
            let listed = landing::listed(hub, task, now.pr, &now.head).await?;
            newer = landing::in_force(listed.as_ref(), &j.row, now);
            if boxed(|| self.follow(hub, &mut j.row, now, listed)).await? {
                rev = j.save(hub, Some(rev)).await?;
            }
        }
        if let Some(saved) = pending
            && boxed(|| train::defers(hub, &saved.value, &j.row, newer.as_deref())).await?
        {
            return Ok(ControlFlow::Break(None));
        }
        let newer = newer.as_deref();
        if sendback.is_some()
            && ready_at.is_some()
            && boxed(|| j.row.conflicts_anew(hub, known)).await?
        {
            sendback = None;
        }
        if sendback.is_none() && (blocked.is_some() || stuck.is_some()) {
            let by = (&rules, rules_doc.revision);
            let back =
                boxed(|| self.unstick(hub, &mut j, stuck.as_ref(), by, (known, newer))).await?;
            (sendback, snapshot, spent) = back;
        }
        if let Some(c) = &mut candidate {
            c.writers.extend(j.row.routing.wrote(visit.as_ref()));
        }
        if let Some(c) = candidate.as_ref() {
            // Failed work goes back, so nobody is asked to read it.
            let at = (sendback.is_none() && !held).then_some(trigger);
            let by = (&rules, rules_doc.revision);
            let read = boxed(|| self.contract_read(hub, &mut j, &mut rev, c, by, at)).await?;
            let ControlFlow::Break(read) = read else {
                return Ok(ControlFlow::Continue(()));
            };
            let read = read.as_ref();
            // The author has a send-back from before the designer's turn was
            // over. One more has the edits, with all that still stands.
            let edits = read.and_then(contract_read::Gate::edits);
            if edits.is_some_and(|e| j.row.routing.lacks(e)) {
                sendback = None;
            }
            snapshot = j.snapshot(hub).await?;
            let contributors = j.row.review.writers.contributors();
            let signer = control(&rules, "architect");
            let independent = signer
                .as_ref()
                .and_then(|s| s.key().ok())
                .is_some_and(|key| contributors.as_ref().is_ok_and(|a| !a.contains(&key)));
            j.row.restore_review_proofs(&mut snapshot);
            let mut work = j.row.work.clone();
            work.writers.extend(c.writers.iter().cloned());
            work.risk = Some(c.class.risk);
            snapshot.tasks.insert(task.clone(), work);
            boxed(|| {
                self.reading.restore(
                    hub,
                    task,
                    &mut snapshot,
                    &rules,
                    Some((&self.landing, tuning)),
                )
            })
            .await?;
            let usage = self.reading.usage(hub).await?;
            let (signed_out, waiting) = allowance::state(hub).await?;
            snapshot.waiting_offers = waiting;
            // List waits using the same instant at which the picker saw the limit.
            let now = hub.clock().now();
            if j.row.routing.quota.is_some() {
                spent = rules.spent(&usage, &signed_out, now);
            }
            let pool = Pool {
                rules: &rules,
                snapshot: &snapshot,
                usage: &usage,
                signed_out: &signed_out,
                now,
            };
            let checks = ReviewChecks {
                row: &j.row,
                candidate: c,
                rules: &rules,
                snapshot: &snapshot,
                landing: &self.landing,
                after: j.row.routing.signoff_after(visit.as_ref()),
                denied: j.row.routing.denied(visit.as_ref()),
            };
            let assumed = checks.assumed_main(main);
            let base = main.or(assumed.as_deref());
            let checked = checks.check(base, None);
            if !j.row.routing.repeated.is_empty() {
                let found = j.row.disputes(c, checked.as_ref().ok(), (known, newer));
                let later = j.row.routing.take_repeated();
                if let Some(found) = found {
                    // The send-back gives way to the reviewer's answer.
                    if let Some(order) = j.row.routing.sendback.take()
                        && !order.sent
                    {
                        j.row.sent_back(&order);
                    }
                    j.row.routing.disputes.extend(found);
                } else {
                    for (ready, order) in &later {
                        crate::wake::sent_back(hub, task, ready.seq, order).await?;
                    }
                }
                j.save(hub, Some(rev)).await?;
                return Ok(ControlFlow::Continue(()));
            }
            let dispute = checked.as_ref().ok();
            let dispute = dispute.and_then(|f| j.row.routing.dispute(visit.as_ref(), task, f));
            said_at = dispute.map_or(ready_at.unwrap_or_default(), dispute::Dispute::ready);
            if let Some(d) = dispute {
                // No other account can answer it.
                let own = d.offer(task, &snapshot);
                spent = rules.spent(&usage, &signed_out, now);
                spent.retain(|o| own.as_ref() == Some(o));
            }
            // Under any other bar the lander wants no sign-off, so an objection
            // holds nothing.
            let withheld = match &checked {
                Ok(facts) => facts.withheld,
                Err(_) => {
                    let after = j.row.review.evidence_after();
                    j.row.proofs.withheld(c.pr, &c.head, after)
                }
            };
            let withheld = withheld
                .filter(|_| c.assessment.bar == Some(Bar::Architect))
                .cloned();
            let mut architect_stop = false;
            if let Some(o) = &withheld {
                let named = o.named();
                let rounds = j.row.routing.architect_rounds(c.pr);
                let count = rounds.map_or(0, |rounds| rounds.count);
                let new = rounds.is_none_or(|rounds| named.at.newer(&rounds.last.at));
                let source = crate::evt::event_at(hub, o.at()).await?;
                let reason = source
                    .as_ref()
                    .and_then(|m| m.body["text"].as_str())
                    .unwrap_or_else(|| o.text());
                let needs_operator = contract_read::needs_operator(reason);
                if needs_operator || (new && count >= tuning.contract_rounds) {
                    let read = contract_read::read_event(named.at.seq);
                    let count = contract_read::round_count(count);
                    let why = format!("{count}; architect withheld sign-off. {read}. {}", o.text());
                    let mut stop = Intent::escalate(c, &rules, why.into(), tuning.escalation_bytes);
                    stop.rule = Some(sendback::FINDINGS.into());
                    signoff = Some(stop);
                    architect_stop = true;
                } else if !j.row.routing.in_dispute(&named)
                    && sendback.as_ref().is_some_and(|back| {
                        back.objection.is_none()
                            || (new
                                && o.step.as_ref().is_some_and(|step| {
                                    j.row.routing.signoff.as_ref().is_some_and(|ask| {
                                        ask.sent && ask.id == *step && j.row.visits(ask)
                                    })
                                }))
                    })
                    && sendback::has_objection_text(reason)
                {
                    // Include new architect feedback alongside the earlier findings.
                    sendback = None;
                }
            }
            if sendback.is_none() {
                let mut objections: Vec<_> = checked
                    .as_ref()
                    .ok()
                    .filter(|facts| !facts.conflict)
                    .map(|facts| {
                        let found = facts.objections.iter();
                        let found = found.filter(|s| !j.row.routing.in_dispute(&s.named()));
                        found
                            .map(|s| s.objection(tuning.review_value_bytes))
                            .collect()
                    })
                    .unwrap_or_default();
                let undisputed = |o: &&Withheld| !j.row.routing.in_dispute(&o.named());
                let told = withheld
                    .as_ref()
                    .filter(|_| !architect_stop)
                    .filter(undisputed);
                objections.extend(told.map(Withheld::objection));
                let raised = sendback::Raised {
                    objections: &objections,
                    edits,
                };
                // The implementor that takes over must leave the reviewer
                // that may still be bound independent. Settle that bind first.
                if let Some(order) = &j.row.routing.review
                    && !order.sent
                    && order.step().is_some()
                    && sendback::starts(&j.row, c, &pool, raised, (known, newer))
                {
                    let order = order.clone();
                    boxed(|| self.supplant(hub, &mut j, &order)).await?;
                    j.row.routing.review = None;
                    j.row.routing.waiting = None;
                    j.row.routing.blocked = None;
                    j.save(hub, Some(rev)).await?;
                    return Ok(ControlFlow::Continue(()));
                }
                let entry = (known, newer);
                sendback = boxed(|| {
                    sendback::correct(
                        (hub, &self.reading),
                        &j.row,
                        c,
                        &pool,
                        raised,
                        entry,
                        &tuning,
                    )
                })
                .await?;
                // An objection that the author cannot answer, sent alone, would
                // keep the reviewer from the answer to a dispute. It waits.
                let alone = objections.len() == 1
                    && raised.edits.is_none()
                    && j.row.found(entry).is_empty();
                if dispute.is_some() && alone {
                    sendback = sendback.filter(|back| !back.untold);
                }
                let at = rules_doc.revision;
                sendback = j.row.or_told(sendback, &rules, at, &tuning);
            }
            let objected = withheld.is_some();
            contested = withheld.and_then(|o| {
                let ready = j.row.routing.contested(&o.named())?;
                Some((o, ready))
            });
            let signed = c.assessment.bar != Some(Bar::Architect)
                || checked.as_ref().is_ok_and(|v| v.signed);
            if signed && c.assessment.bar == Some(Bar::Architect) {
                signed_pr = Some(c.pr);
            }
            // The author has an objection that no Ready disputes. The architect
            // is asked again at a new head, or once a Ready at this one does.
            if !architect_stop && !signed && (contested.is_some() || !objected) {
                signoff = Some(if independent {
                    let mut why = match &contested {
                        Some((o, ready)) => dispute::sign_again(o, ready.seq),
                        None => "architect bar applies".to_owned(),
                    };
                    let after = j.row.routing.signoff_after(visit.as_ref()).seq;
                    // With an objection, that is why the lander finds none,
                    // unless a signoff has answered it since.
                    let refused = checked.as_ref().is_ok_and(|v| v.signoff_refused);
                    if after > 0 && (contested.is_none() || refused) {
                        why += &format!(
                            "; the lander finds no signoff that counts (EVT {after}): sign again, a copy of the same text does not count"
                        );
                    }
                    // The same words each time: this asks once more, and not
                    // again for each answer that cannot be proved either.
                    if checked.as_ref().is_ok_and(|v| v.signoff_unproved) {
                        why += "; EVT no longer shows that an earlier signoff is new: sign again, in answer to this request";
                    }
                    why += ". If you cannot read the change, begin your blocked answer with `could not read`. If you need a person to decide, begin with `needs a human decision`.";
                    Intent::new(c, "signoff", signer, why)
                } else {
                    Intent::escalate(
                        c,
                        &rules,
                        "no independent architect configured".into(),
                        tuning.escalation_bytes,
                    )
                });
            }
            let doc = if c.assessment.review_receipt {
                let doc = PolicyDoc::read(hub).await.map_err(anyhow::Error::msg)?;
                ensure!(
                    doc.revision() == rules_doc.revision.0,
                    "rules changed during review"
                );
                Some(doc)
            } else {
                None
            };
            // Ask the lander before another review of what may still carry.
            let proof = |require_clear| {
                checks
                    .carries()
                    .into_iter()
                    .filter_map(|carry| checks.check(base, carry).ok())
                    .find(|facts| {
                        landing::reviewed(
                            doc.as_ref(),
                            facts,
                            &tuning,
                            &contract_read::held(read, facts),
                            require_clear,
                        )
                    })
                    .map(|facts| facts.newest)
            };
            let reviewed = if sendback.is_none() && dispute.is_none() {
                proof(true)
            } else {
                None
            };
            let holds = reviewed.is_some();
            let mut last = false;
            let mut kept = None;
            // Admission is independent of the work still owed to the reviewer
            // and architect. The operator's land step comes here too.
            if let Ok(facts) = &checked
                && let Some(join) =
                    join::Join::read(&rules, task, &c.head, &facts.change, &tuning, now)
                && (!join.sign || signed)
                && (!join.pull || read.is_none_or(|r| r.open()))
                && !facts.conflict
                && sendback.as_ref().is_none_or(|back| back.allows_join(&join))
                && (!join.findings || (facts.open_finding.is_none() && dispute.is_none()) || holds)
            {
                let newest = if !join.review {
                    Some(facts.newest)
                } else if holds || (sendback.is_none() && dispute.is_none() && join.findings) {
                    reviewed
                } else {
                    proof(join.findings)
                };
                evidence = newest.map(|at| (at, join));
            }
            if !holds
                && dispute.is_none()
                && checked
                    .as_ref()
                    .is_ok_and(|facts| !facts.conflict && facts.open_finding.is_none())
                && let Some(order) = &j.row.routing.review
                && order.sent
                && j.row.reviews_now(order)
                && match &sendback {
                    Some(back) => {
                        back.objection.is_some()
                            && back.told_findings.as_ref().is_some_and(Vec::is_empty)
                            && back.edits.is_none()
                            && back.conflict.is_none()
                            && j.row.found((known, newer)).is_empty()
                    }
                    None => !j.row.routing.left(Some(order)) && j.row.routing.kept_review(order),
                }
                && !j.row.answered(hub, order).await?
            {
                keep_review = sendback.is_some();
                kept = sendback.is_none().then_some(order);
            }
            if sendback.is_none()
                && let Some(why) = j.row.routing.broken(visit.as_ref())
            {
                // No reviewer and no signoff mends a chain of turns.
                let why = why.into();
                review = Some(Intent::escalate(c, &rules, why, tuning.escalation_bytes));
            } else if !holds && !keep_review {
                review = match checked.map_err(Why::from).and_then(|facts| {
                    // What goes back asks for no further review.
                    if sendback.is_some() && !facts.conflict {
                        return Ok(None);
                    }
                    if let Some(d) = dispute {
                        return Ok(Some(dispute::ask(&j.row, c, d, &facts, &pool, &tuning)));
                    }
                    let open = facts.open_finding;
                    let next = match &doc {
                        Some(doc) => plan_item(
                            &j.row,
                            c,
                            doc,
                            &facts,
                            &pool,
                            base,
                            tuning,
                            read,
                            kept,
                            &mut last,
                            &mut waiting_offers,
                        )?,
                        // No review is due, but contradictions stop the ask.
                        None if facts.conflict => {
                            return Err("conflicting evidence for landing".into());
                        }
                        None => None,
                    };
                    match (next, open) {
                        // Its reviewer was not asked, so nothing goes back.
                        (None, Some(at)) if sendback.is_none() => Err(format!(
                            "the finding at EVT {at} has no later clean receipt that counts"
                        )
                        .into()),
                        (want, _) => Ok(want),
                    }
                }) {
                    Ok(want) => want,
                    Err(e) => Some(Intent::escalate(c, &rules, e, tuning.escalation_bytes)),
                };
                early = last
                    && read
                        .and_then(|r| r.through())
                        .is_some_and(|through| j.row.asked_by(through));
            } else if holds && let Some(read) = read.filter(|r| !r.open()) {
                // No review is due, and the landing waits for the read.
                review = read.reason(c, &rules, &tuning);
            }
            // No single gate of the lander serves it, so do not ask.
            if evidence.is_some()
                && let Some(why) = &c.area.unserved
            {
                evidence = None;
                let why = format!("no landing is asked for: {why}").into();
                let mut stop = Intent::escalate(c, &rules, why, tuning.escalation_bytes);
                stop.rule = Some("area-unserved".into());
                review = Some(stop);
            }
            // Any account that is back can help, also where a full one is the
            // first cause. A dispute waits for its own.
            let mut asked = [&review, &sendback].into_iter().flatten();
            if dispute.is_none()
                && asked.any(|i| matches!(i.waits, Some(For::Room | For::Allowance)))
            {
                spent = rules.spent(&usage, &signed_out, now);
            }
        }
        if signed_pr.is_some_and(|pr| j.row.routing.architect_rounds(pr).is_some()) {
            j.row.routing.architect_rounds = None;
            rev = j.save(hub, Some(rev)).await?;
        }
        if j.row.routing.waits_for_account() || !spent.is_empty() {
            // It waits for an account only while no reviewer can be picked.
            let refused = |i: &Intent| i.waits.is_some() || i.missing.is_some();
            if ![&review, &sendback].into_iter().flatten().any(refused) {
                spent.clear();
                waiting_offers.clear();
            }
            if j.row.routing.await_usage(trigger, spent, waiting_offers) {
                rev = j.save(hub, Some(rev)).await?;
            }
            allowance::set(hub, task, j.row.waits_for_usage()).await?;
        }
        let ask = candidate.as_ref().zip(evidence).map(|(c, (newest, join))| {
            let ready = ready_at.unwrap_or_default();
            Ask {
                change: c,
                join,
                ready,
                newest: newest.or_newer(ready),
                rules: rules_doc.revision,
                main,
                known,
                limits: Limits::new(&rules, &tuning),
                now: hub.clock().now(),
            }
        });
        let mut alert = None;
        let mut unrun_alert = false;
        if !held
            && let (Some(ask), Some(now)) = (&ask, &visit)
            && let dropped = !j.row.refusals.drops(now, task.issue).is_empty()
            && let Some(why) = j.row.routing.attention(task, ask, Some(now), dropped)
            && let intent = Intent::escalate(ask.change, &rules, why.into(), tuning.escalation_bytes)
            // Review already owns a shared alert, such as a broken chain.
            // Leave its saved order in place even during migration.
            && review.as_ref() != Some(&intent)
        {
            let told = j.row.routing.unrun_told(now);
            let matches_alert = |order: &Order| {
                if !now.holds(order.visit()) {
                    return false;
                }
                let mut want = intent.clone();
                want.recipient = order.intent.recipient.clone();
                order.matches(&want, None)
            };
            // Older rows kept landing alerts in the review slot. The
            // decision may already be out while its note is still due.
            if j.row.routing.alert.is_none()
                && j.row.routing.review.as_ref().is_some_and(matches_alert)
            {
                j.row.routing.alert = j.row.routing.review.take().map(Box::new);
                rev = j.save(hub, Some(rev)).await?;
            }
            let saved = j.row.routing.alert.as_deref().filter(|o| matches_alert(o));
            let due = match saved {
                _ if told != Some(true) => true,
                Some(order) if order.intent.recipient == intent.recipient => true,
                // A new controller may take an alert whose decision is still
                // unpublished. Once published, the decision fixes its recipient.
                Some(order) if !order.sent => {
                    published(hub, &order.decision(task), None).await?.is_none()
                }
                _ => false,
            };
            if due {
                unrun_alert = told.is_some();
                alert = Some(intent);
            }
        }
        for (slot, want) in [
            (Slot::Signoff, signoff),
            (Slot::Sendback, sendback),
            (Slot::Alert, alert),
            (Slot::Review, review),
        ] {
            let reviewing = slot == Slot::Review;
            let mut by = None;
            if held {
                if !reviewing || !j.row.routing.reviews_by_step(visit.as_ref()) {
                    continue;
                }
                if want.as_ref().is_none_or(|i| i.action != "review") {
                    if let Some(pass) = &mut j.row.routing.pass {
                        let why = want.map(|i| i.reason);
                        pass.why = why.or(Some("no review is due at this head now".into()));
                        rev = j.save(hub, Some(rev)).await?;
                    }
                    continue;
                }
                // It is over with the save of its order. An order whose bind has
                // no outcome hands it on to the one that takes its place.
                by = j.row.routing.pass.take().map(|p| Box::new(p.asked));
                let open = j.row.routing.review.as_ref().filter(|o| !o.sent);
                by = by.or_else(|| open.and_then(|o| o.by.clone()));
            }
            let old = j.row.routing.slot(slot).as_deref().cloned();
            if reviewing && keep_review && want.is_none() {
                continue;
            }
            // What was asked for this head stands until the read is there. Else
            // that read would ask the same again (#3738).
            if reads
                && slot != Slot::Sendback
                && old.as_ref().is_some_and(|o| o.sent && j.row.visits(o))
            {
                continue;
            }
            // Its turn is over with no answer, so the same request is due again.
            let unread = reviewing && j.row.routing.unread(old.as_ref());
            let unrun_alert = slot == Slot::Alert && unrun_alert;
            let same = match (&old, &want) {
                (Some(o), Some(i)) => {
                    (if blocked.is_some() {
                        j.row.visits(o)
                    } else {
                        visit.as_ref().is_some_and(|v| v.holds(o.visit()))
                    }) && (unrun_alert || !(unread || reviewing && early))
                        && o.matches(i, (!unrun_alert).then_some(rules_doc.revision))
                }
                (None, None) => true,
                _ => false,
            };
            if same && old.as_ref().is_none_or(|o| o.sent) {
                if reviewing && want.is_none() && j.row.routing.waiting.take().is_some() {
                    j.row.routing.blocked = None;
                    rev = j.save(hub, Some(rev)).await?;
                }
                // A repeat of a request that an earlier version sent needs it.
                if reviewing
                    && let Some(needs) = want.as_ref().and_then(|i| i.needs_effort)
                    && let Some(order) = j.row.routing.review.as_mut()
                    && order.intent.needs_effort != Some(needs)
                {
                    order.intent.needs_effort = Some(needs);
                    rev = j.save(hub, Some(rev)).await?;
                }
                continue;
            }
            if reviewing
                && by.is_none()
                && old.is_none()
                && j.row.routing.waiting.is_some()
                && j.row
                    .routing
                    .blocked
                    .as_ref()
                    .is_some_and(|(r, i)| *r == rules_doc.revision && Some(i) == want.as_ref())
            {
                continue;
            }
            // By an old reading it is judged again. Nothing of it is saved, and the
            // journal is loaded before the next reading begins.
            let starts = want.as_ref().is_some_and(Intent::starts);
            if starts && !j.fresh() {
                self.reading.end();
                return Ok(ControlFlow::Continue(()));
            }
            if reviewing && !same {
                j.row.routing.waiting = None;
                j.row.routing.blocked = None;
            }
            let order = if same {
                let mut order = old.unwrap();
                order.intent.needs_effort = want.as_ref().and_then(|i| i.needs_effort);
                // An unpublished pick can be authorized again under the new
                // revision. Preserve its id for any in-flight bridge bind.
                if (order.revision != rules_doc.revision || by.is_some())
                    && hub.fetch(&order.id).await?.is_none()
                {
                    order.revision = rules_doc.revision;
                    order.by = by.or(order.by);
                    j.row.routing.set_slot(slot, Some(order.clone()));
                }
                order
            } else {
                if let Some(previous) = &old
                    && !previous.sent
                {
                    let evidence = boxed(|| self.supplant(hub, &mut j, previous)).await?;
                    // The implementor started after all. The next delivery
                    // finds that bind and finishes its send-back.
                    ensure!(
                        slot != Slot::Sendback
                            || previous.step().is_none()
                            || evidence != Evidence::Written,
                        "send-back bind won during routing"
                    );
                    // A late write or void can consume the proposed number.
                    // Rebuild this pick from the updated history on redelivery.
                    if let Some(step) = previous.step()
                        && want
                            .as_ref()
                            .and_then(|i| i.reviewer.as_ref())
                            .is_some_and(|(w, b)| {
                                w == step.worker && b.number == step.binding.number
                            })
                        && snapshot
                            .workers
                            .get(step.worker)
                            .is_none_or(|h| h.last_number < step.binding.number)
                    {
                        j.row.routing.set_slot(slot, None);
                        if let (Some(by), Some(i)) = (by, &want) {
                            j.row.routing.pass = Some(Pass::review(*by, i));
                        }
                        j.save(hub, Some(rev)).await?;
                        bail!("binding settled during routing");
                    }
                    // The void was waited for. The next round finds it settled.
                    if starts && !j.fresh() {
                        self.reading.end();
                        return Ok(ControlFlow::Continue(()));
                    }
                }
                let supersedes = match &old {
                    Some(o) if o.sent || hub.fetch(&o.id).await?.is_some() => Some(o.id.clone()),
                    _ => None,
                };
                let mut want = want;
                if let Some(i) = &mut want
                    && i.action == "review"
                {
                    let runs = &j.row.routing.tested;
                    i.words = Some(tested::words(hub, runs, said_at, &i.head, &tuning).await?);
                }
                if let Some(i) = &mut want
                    && i.action == "signoff"
                    && let Some((o, ready)) = &contested
                {
                    let objection = dispute::objected(hub, o, &tuning).await?;
                    let answer = dispute::words(hub, *ready, &i.head, &tuning).await?;
                    i.words = Some(objection + &answer);
                }
                let from = self.place_of(hub, trigger).await?;
                let next = want.map(|intent| {
                    let visit = ready_at.or(old.as_ref().map(Order::visit));
                    let visit = visit.unwrap_or_default();
                    let bind = intent.reviewer.as_ref().is_some_and(|(w, b)| {
                        snapshot.workers.get(w).and_then(|h| h.current.as_ref()) != Some(b)
                    });
                    Order {
                        // A rules or main event routes every task at its trigger.
                        id: format!(
                            "{}-{trigger}-{}-{}",
                            if slot == Slot::Sendback {
                                "sendback"
                            } else {
                                "review"
                            },
                            rev.0,
                            crate::review::scope(task)
                        ),
                        trigger,
                        trigger_origin: from.origin,
                        visit: visit.seq,
                        visit_origin: visit.origin,
                        intent,
                        revision: rules_doc.revision,
                        supersedes,
                        bind,
                        sent: false,
                        again: None,
                        by,
                    }
                });
                if reviewing
                    && let Some(previous) = old.filter(|o| o.sent && o.intent.action == "review")
                {
                    j.row.routing.last_review = Some(Box::new(previous));
                }
                j.row.routing.set_slot(slot, next.clone());
                let Some(order) = next else {
                    rev = j.save(hub, Some(rev)).await?;
                    continue;
                };
                if order.bind
                    && let Some((w, b)) = &order.intent.reviewer
                {
                    j.reserve(w, b)?;
                }
                order
            };
            if slot == Slot::Sendback && order.step().is_some() {
                // Only this bind's own refusal says what to wait for now.
                j.row.routing.waiting = None;
                j.row.routing.blocked = None;
            }
            if unrun_alert {
                j.row.routing.told_controller();
            }
            rev = j.save(hub, Some(rev)).await?;
            let revision = rules_doc.revision;
            let done =
                boxed(|| self.deliver(hub, &mut j, &order, &mut rev, revision, same)).await?;
            match done {
                Delivery::Sent => {
                    j.row.routing.slot(slot).unwrap().sent = true;
                    j.row.sent_back(&order);
                    if reviewing && order.intent.action == "review" {
                        j.row.routing.retire_review_retry();
                    }
                    // A bind that won is finished before what sets it aside.
                    let sent = j.row.routing.sendback.as_ref();
                    if slot == Slot::Sendback
                        && elsewhere
                        && sent.is_some_and(|o| j.row.for_gate(o))
                    {
                        j.save(hub, Some(rev)).await?;
                        return Ok(ControlFlow::Continue(()));
                    }
                }
                Delivery::Pending => continue,
                // The order stays, so that the next pick supersedes it.
                Delivery::Superseded => return Ok(ControlFlow::Continue(())),
                Delivery::Refused(why) => {
                    j.row.routing.set_slot(slot, None);
                    // The bridge judged no bind, so the operator's step stands.
                    if (why == LATE || why.is_empty())
                        && let Some(by) = &order.by
                    {
                        let by = by.as_ref().clone();
                        j.row.routing.pass = Some(Pass::review(by, &order.intent));
                    }
                    let waits = j.row.routing.waiting.is_some();
                    if reviewing && waits {
                        j.row.routing.blocked = Some((order.revision, order.intent.planned()));
                    } else if why == LATE || (!reviewing && !waits && why.is_empty()) {
                        // No later event tries this again. The next delivery
                        // makes a new pick under its own request.
                        j.save(hub, Some(rev)).await?;
                        bail!("the bind was not taken in time: trying again");
                    } else if !reviewing && !waits {
                        let unbound = sendback::Unbound::new(&order, &why, &tuning);
                        j.row.routing.unbound = Some(Box::new(unbound));
                        j.save(hub, Some(rev)).await?;
                        return Ok(ControlFlow::Continue(()));
                    }
                }
            }
            rev = j.save(hub, Some(rev)).await?;
        }
        if let Some(ask) = ask.as_ref().filter(|ask| !held || lands || !ask.join.hold) {
            // A request that the lander refuses at once has no later event.
            return match boxed(|| self.land(hub, &mut j, rev, trigger, ask)).await? {
                Asked::Changed => Ok(ControlFlow::Continue(())),
                Asked::Settled => Ok(ControlFlow::Break(None)),
                Asked::Later(later) => Ok(ControlFlow::Break(Some(later))),
            };
        }
        Ok(ControlFlow::Break(None))
    }

    /// Retire an order that another takes the place of. If its bind was
    /// written, the reviewer is bound: put that on record. A send-back whose
    /// bind won is not replaced but finished, which records it.
    async fn supplant(&self, hub: &dyn Hub, j: &mut Journal, order: &Order) -> Result<Evidence> {
        let evidence = self.retire(hub, j, order).await?;
        if evidence == Evidence::Written
            && order.step().is_some()
            && order.intent.action != "sendback"
        {
            let decision = order.decision(&j.row.task);
            if published(hub, &decision, None).await?.is_none() {
                hub.publish(decision).await?;
            }
        }
        Ok(evidence)
    }

    async fn retire(&self, hub: &dyn Hub, j: &mut Journal, order: &Order) -> Result<Evidence> {
        let Some(step) = order.step() else {
            return Ok(Evidence::Written);
        };
        let step = step.of_life(j.row.life());
        let b = step.binding;
        if hub.fetch(&order.id).await?.is_some() {
            return Ok(Evidence::Written);
        }
        let mut evidence = reconcile((hub, &self.reading), &step, "", &mut None).await?;
        if evidence == Evidence::Unknown {
            let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds.into());
            let answer = self.reading.ask(hub, step.void(), until).await?;
            evidence = reconcile((hub, &self.reading), &step, "", &mut None).await?;
            if evidence == Evidence::Unknown && matches!(answer, Answer::NoAnswer { .. }) {
                return Err(Unanswered::of(&step).into());
            }
        }
        ensure!(
            evidence != Evidence::Unknown,
            "waiting for obsolete bind or void"
        );
        if evidence == Evidence::Voided {
            j.reservations
                .retain(|(w, held)| w != step.worker || held != b);
        }
        Ok(evidence)
    }

    /// Whether a review that needs an effort still has its reviewer at it. A
    /// bind that was written once can have been followed by another.
    async fn holds_effort(&self, hub: &dyn Hub, proofs: &Proofs, order: &Order) -> Result<bool> {
        let intent = &order.intent;
        let Some((w, b)) = intent
            .reviewer
            .as_ref()
            .filter(|_| intent.action == "review")
        else {
            return Ok(true);
        };
        let needs = match intent.needs_effort {
            Some(needs) => needs,
            // Its stage is not on record. Any that its reviewer could have by the
            // rules that it was picked by counts, and so do rules that are gone.
            None => {
                let doc = PolicyDoc::read_at(hub, order.revision).await;
                let rows = doc.as_ref().and_then(|d| d.rows().ok());
                rows.is_none_or(|p| p.role_needs_effort(&w.role))
            }
        };
        if !needs {
            return Ok(true);
        }
        let mut now = Snapshot::default();
        if let Some(unread) = unread_worker(hub, w).await? {
            return Err(unread.into());
        }
        if let Some(doc) = hub.doc_get(&closing::doc_key(&w.seat())?).await? {
            if !closing::is_of(&doc.value, w) {
                // A pick goes by its bindings all the same, and would choose this
                // one again. The task waits until the document is put right.
                let seat = w.seat().written();
                let why = format!("the document of {seat} names another task");
                return Err(Unreadable(why).into());
            }
            now.seat(doc.value)?;
        }
        let holds = proofs.holds(w, b, &now);
        if !holds {
            // The next pick has to see what is bound now.
            self.reading.end();
        }
        Ok(holds)
    }

    async fn deliver(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        order: &Order,
        rev: &mut Revision,
        rules: Revision,
        retry: bool,
    ) -> Result<Delivery> {
        let decision = order.decision(&j.row.task);
        let check = async |rev: Revision| {
            ensure!(
                hub.doc_get(RULES)
                    .await?
                    .is_some_and(|d| d.revision == rules)
                    && hub.doc_get(KEY).await?.is_some_and(|d| d.revision == rev),
                "routing inputs changed"
            );
            Ok::<_, anyhow::Error>(())
        };
        check(*rev).await?;
        // The author's worker or topic is there already. Its decision names
        // the note, so the note goes first.
        if order.told_first() {
            self.tell(hub, &j.row.task, order).await?;
            return Ok(Delivery::Sent);
        }
        if published(hub, &decision, None).await?.is_none() {
            if let Some(step) = order.step() {
                let step = step.of_life(j.row.life());
                let b = step.binding;
                match reconcile((hub, &self.reading), &step, "", &mut None).await? {
                    Evidence::Written => (),
                    Evidence::Voided => return Ok(Delivery::Refused(String::new())),
                    Evidence::Unknown => {
                        if again::waits_for_host(hub, &j.row.task, &b.host).await? {
                            return Err(Unanswered::known(&step).into());
                        }
                        let until =
                            hub.clock().now() + chrono::Duration::seconds(self.bind_seconds.into());
                        let request = step.bind();
                        let id = request.id.clone().unwrap();
                        let answer = self.reading.ask(hub, request, until).await?;
                        let silent = matches!(answer, Answer::NoAnswer { .. });
                        let reply = match answer {
                            Answer::Reply(answer) => {
                                let (reply_id, reply) =
                                    Reply::of(&answer.body).context("bad bind reply")?;
                                ensure!(id == reply_id, "wrong bind reply");
                                Some(reply)
                            }
                            _ => None,
                        };
                        if !reply.as_ref().is_some_and(|r| r.state == State::Done) {
                            let refusal = reply.filter(|r| r.state == State::Refused);
                            let why = refusal
                                .as_ref()
                                .and_then(|r| r.reason.as_deref())
                                .unwrap_or_default();
                            let mut evidence = reconcile(
                                (hub, &self.reading),
                                &step,
                                why,
                                &mut j.row.routing.waiting,
                            )
                            .await?;
                            // Its number is gone, whatever the refusal says.
                            let why = match evidence {
                                Evidence::Voided => "",
                                _ => why,
                            };
                            if evidence == Evidence::Unknown {
                                if silent {
                                    return Err(Unanswered::of(&step).into());
                                }
                                ensure!(refusal.is_some(), "bind not complete");
                                if retry {
                                    // Save the wait before the void. The first bind can
                                    // still win, in which case delivery must continue.
                                    if j.row.routing.waiting.is_some() {
                                        *rev = j.save(hub, Some(*rev)).await?;
                                    }
                                    evidence = self.retire(hub, j, order).await?;
                                }
                            }
                            if evidence != Evidence::Written {
                                j.reservations
                                    .retain(|(w, held)| w != step.worker || held != b);
                                return Ok(Delivery::Refused(why.to_owned()));
                            }
                        } else if b.effort.is_some() {
                            // The reply does not say what was bound. Send no
                            // request before the document has this very effort.
                            let evidence =
                                reconcile((hub, &self.reading), &step, "", &mut None).await?;
                            match evidence {
                                Evidence::Written => (),
                                Evidence::Voided => return Ok(Delivery::Refused(String::new())),
                                Evidence::Unknown => bail!("the bind's effort is not acknowledged"),
                            }
                        }
                    }
                }
            }
            if order.bind {
                j.row.routing.waiting = None;
            }
            if !self.holds_effort(hub, &j.row.proofs, order).await? {
                return Ok(Delivery::Superseded);
            }
            check(*rev).await?;
            hub.publish(decision).await?;
        }
        if let Some(to) = &order.intent.recipient {
            check(*rev).await?;
            let Some(note) = order.note(&j.row.task, self.notes.as_ref()) else {
                return Ok(Delivery::Pending);
            };
            let seq = if let Some(seq) = published(hub, &note, Some(to)).await? {
                seq
            } else {
                // The binding can have changed since the decision went out.
                if !self.holds_effort(hub, &j.row.proofs, order).await? {
                    return Ok(Delivery::Superseded);
                }
                self.notes.send(hub, to, note).await?
            };
            if order.intent.action == "signoff" {
                j.row.proofs.requested(seq, order.cause());
            }
            if order.intent.action == "review"
                && let Some((w, b)) = &order.intent.reviewer
            {
                j.row
                    .proofs
                    .sent(seq, order.cause(), &order.intent.head, order.visit(), w, b)
            }
        }
        if order.intent.action == "escalate" && order.intent.waits == Some(For::Family) {
            // Record the family wait after the alarm so it is the visible wait.
            let park = Draft::new(
                "evt.coordinator.decision",
                json!({"trigger":order.trigger,"action":"park","rule":"ready-review",
                    "state":"applied","for":"family","to":null,"candidates":[],
                    "reason":order.intent.reason}),
            )
            .v(2)
            .id(format!("family-{}", order.id))
            .about(order.about(&j.row.task));
            if published(hub, &park, None).await?.is_none() {
                check(*rev).await?;
                hub.publish(park).await?;
            }
        }
        Ok(Delivery::Sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Time;

    #[test]
    fn two_kept_readies_at_one_place_keep_the_evt_of_each() {
        let of = |s| At {
            seq: 80,
            origin: Some(Origin::of(Time::UNIX_EPOCH + chrono::Duration::seconds(s))),
        };
        let (fresh, old) = (of(100), of(0));
        let mut routing = Routing::default();
        routing.repeat(fresh, "order".into());
        routing.repeat(old, "order".into());
        assert_eq!(routing.repeated_at(), [fresh, old]);
        // An earlier version added one of its own.
        routing.repeated.push((90, "order".into()));
        let bare = |seq| At { seq, origin: None };
        assert_eq!(routing.repeated_at(), [80, 80, 90].map(bare));
        let kept = routing.take_repeated();
        assert_eq!(kept.len(), 3);
        assert!(routing.repeated_at().is_empty() && routing.repeated_in.is_empty());
    }
}
