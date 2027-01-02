//! One land ask per change, from candidates.rs and routing.rs. The lander's
//! queue holds the asks and only its typed answers end one. Save the step
//! and its request before asking. A retry asks again under the same id,
//! whatever the reply to an earlier try was.
use super::*;
use crate::{
    Bar, Candidate,
    again::Later,
    events::AskedBy,
    evt::{At, Origin},
    lander::{ANSWERS, Answer as Said, Review, Signoff, What},
    proof::{Checked, Proofs},
    refusal::{self, Refusal, Refusals},
    review::{History, Visit},
    review_judge::{Held, Outcome, judge_held},
    review_policy::PolicyDoc,
    tuning::Tuning,
    unrun::Limits,
};
use hgl_ai_kit::{About, Draft, Time, hub::new_id};
use serde_json::json;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Land {
    id: String,
    trigger: u64,
    // The Ready that the step rests on.
    visit: u64,
    pr: u64,
    head: String,
    revision: Revision,
    reason: String,
    // The earlier head that was reviewed, where this one only mends its small
    // findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mended: Option<String>,
    supersedes: Option<String>,
    // The step's one request. Any try of it can still reach the lander, and a
    // second id beside it could undo a drop. So it changes only once the
    // lander says that it did not take it and to ask again.
    request: String,
    // The task's life when the step was made. The kit refuses a request that
    // comes again with another body, so the step keeps it. None in the first
    // life, and in a step that an earlier version saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    life: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule: Option<join::Rule>,
    // A queue wait before the first receipt is not a rejection of evidence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    parallel_review: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    parallel_sign: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    without_merges: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    without_findings: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    without_hold: bool,
    // The request that made the lander's entry, once that is seen. An ask
    // for a listed head changes the entry and keeps its first request.
    entry: Option<String>,
    // First observation of an adopted entry. A recovered train can lack
    // request IDs, so a later replacement cannot stand for the old ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry_seen: Option<(Time, u64)>,
    // The entry of the step before, which the lander's refusal ended.
    prior: Option<String>,
    // Evidence through this place did not give the lander its review.
    denied_at: u64,
    // The latest review judgment rejected the evidence, even if a later
    // queue status did not judge review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_rejection: Option<At>,
    // Older rows also set this for a missing receipt. Check the answer once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_rejection: Option<At>,
    // Families that wrote the change, by the lander's chain of turns.
    wrote: BTreeSet<String>,
    // The newest status, and the head at which it finds that chain broken.
    status: (u64, Option<String>),
    // The newest status finds no review that counts. This is its place.
    #[serde(default)]
    missing: Option<u64>,
    // The newest status finds no signoff that counts. This is its place.
    #[serde(default)]
    unsigned: Option<u64>,
    // Signoffs through this place did not count for the lander.
    #[serde(default)]
    signoff_after: u64,
    // The EVT that each of these places is of.
    #[serde(default)]
    origins: Origins,
    // The answers that had ended an ask by this place are older than the
    // step. A newer one can be of the entry that its request joined.
    #[serde(default)]
    seen: u64,
    // The lander's last answer was a fault of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fault: Option<Fault>,
    // What its gate that was not run waits for.
    #[serde(default)]
    unrun: Unrun,
    // The operator asked for this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<AskedBy>,
    // The operator asks for another step at this head, in place of this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wanted: Option<AskedBy>,
    state: Standing,
}

/// The EVT of each of a step's places.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Origins {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    denied: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missing: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unsigned: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signoff: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seen: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    visit: Option<Origin>,
}

/// An answer of the lander that EVT holds.
enum Word {
    Status(Said),
    Refused(Refusal),
}

impl Word {
    fn request(&self) -> Option<&str> {
        match self {
            Self::Status(a) => a.request.as_deref(),
            Self::Refused(r) => Some(&r.request),
        }
    }

    /// Whether it finds no review that counts.
    fn denies(&self) -> bool {
        match self {
            Self::Status(a) => {
                matches!(
                    a.what,
                    What::Status(Review::Missing | Review::Failed | Review::Wrote(_), _)
                )
            }
            Self::Refused(r) => r.failure == "review",
        }
    }

    /// Whether it finds no signoff that counts.
    fn unsigned(&self) -> bool {
        matches!(self, Self::Status(a) if matches!(a.what, What::Status(_, Signoff::Missing)))
    }
}

/// The gate of this head that was not run. Nothing runs for the change until
/// the step is asked for again.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Unrun {
    /// The steps before this one, in a row, that took the place of one whose
    /// gate was not run.
    #[serde(default)]
    done: usize,
    /// When the next step is due, once this one has its answer.
    #[serde(default)]
    due: Option<Time>,
    /// The escalation order for this step has been saved.
    #[serde(default)]
    told: bool,
    /// The controller was told of a step before, so nothing more is said.
    #[serde(default)]
    known: bool,
}

/// Faults of the lander in a row, for one step.
#[derive(Clone, Serialize, Deserialize)]
struct Fault {
    /// No try goes out before this, whatever event routes the task.
    due: Time,
    times: u64,
}

impl Fault {
    /// One is no news: a push that is under way refuses an ask as well.
    fn later(&self) -> Later {
        Later::Fault {
            at: self.due,
            failing: self.times > 1,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
enum Standing {
    /// An ask is due, or was sent without a known answer.
    Asking,
    /// The lander took the ask. Only its own events end it.
    Queued,
    /// The lander did not take the request itself.
    Denied {
        seq: u64,
        /// The EVT that `seq` is of.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<Origin>,
        main: Option<String>,
        reason: String,
    },
    Refused(Refusal),
    Dropped,
    Landed(u64),
    Closed(u64),
}

/// A land step that only a new head or a person's command moves on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeadEnd {
    /// The operator dropped the head.
    Dropped,
    /// Its gate was not run, no try is left and the controller was told once.
    NotRun,
}

/// What came of a change's land ask.
pub(super) enum Asked {
    /// Nothing more is due here.
    Settled,
    /// What the lander said can change the route: it refused the request
    /// itself, or a status that it gave earlier now counts.
    Changed,
    /// The ask waits for the lander, and is due again then.
    Later(Later),
}

impl Asked {
    fn told(changed: bool) -> Self {
        if changed {
            Self::Changed
        } else {
            Self::Settled
        }
    }
}

impl Land {
    pub(in crate::dispatch) fn open(&self) -> bool {
        matches!(self.state, Standing::Asking | Standing::Queued)
    }

    pub(in crate::dispatch) fn pr(&self) -> u64 {
        self.pr
    }

    /// What a wait for the lander says.
    pub(in crate::dispatch) fn waiting(&self) -> String {
        let pr = self.pr;
        match &self.mended {
            Some(head) => format!("Waiting for the lander on PR #{pr}: {}.", says_mended(head)),
            None => format!("Waiting for the lander on PR #{pr}."),
        }
    }

    pub(in crate::dispatch) fn covers(&self, now: &Visit) -> bool {
        self.pr == now.pr && self.head == now.head && now.holds(self.visit_at())
    }

    /// Whether this request made the entry that the step stands in. A new
    /// entry replaces one that ended, whose late events say nothing of it.
    fn names(&self, request: Option<&str>) -> bool {
        request == Some(self.entry.as_ref().unwrap_or(&self.request))
    }

    fn trigger_at(&self) -> At {
        At {
            seq: self.trigger,
            origin: self.origins.trigger,
        }
    }

    fn visit_at(&self) -> At {
        At {
            seq: self.visit,
            origin: self.origins.visit,
        }
    }

    fn seen_at(&self) -> At {
        At {
            seq: self.seen,
            origin: self.origins.seen,
        }
    }

    fn status_at(&self) -> At {
        At {
            seq: self.status.0,
            origin: self.origins.status,
        }
    }

    /// Evidence through this place did not give the lander its review.
    fn denied_through(&self) -> At {
        At {
            seq: self.denied_at,
            origin: self.origins.denied,
        }
    }

    fn rejected_review(&self) -> Option<At> {
        match &self.state {
            // A carry cutoff alone does not prove the lander rejected a review.
            Standing::Queued if self.status.1.is_none() => self.confirmed_rejection,
            Standing::Refused(r) if r.failure == "review" => Some(r.at()),
            _ => None,
        }
    }

    /// Signoffs through this place did not count for the lander.
    fn unsigned_through(&self) -> At {
        At {
            seq: self.signoff_after,
            origin: self.origins.signoff,
        }
    }

    /// Whether a word of the lander at this place is news to the step.
    fn news(&self, at: At) -> bool {
        // A status that nothing dates can still be the newest. What is older
        // than a denial, or than a word against the signoff, takes that back in
        // no case. The word at that very place can have yet to come.
        let undated = self.origins.status == Some(Origin::GONE);
        let cutoff = self.denied_through().or_newer(self.unsigned_through());
        at.newer(&self.status_at()) && !(undated && cutoff.newer(&at))
    }

    fn deny(&mut self, at: At) {
        if at.newer(&self.denied_through()) {
            (self.denied_at, self.origins.denied) = (at.seq, at.origin);
            // This head needs a review of its own then.
            self.mended = None;
        }
    }

    async fn rejected_at(&self, hub: &dyn Hub, said: &Refusals, at: At) -> Result<bool> {
        let entry = self.entry.as_ref().unwrap_or(&self.request);
        let rejects =
            |a: &Said| matches!(a.what, What::Status(Review::Failed | Review::Wrote(_), _));
        if let Some(a) = said.heard(entry)
            && a.pr == self.pr
            && a.head.as_ref() == Some(&self.head)
            && a.at().same_place(&at)
            // Older readers also stored a failed receipt without writer
            // details as Missing. Only the original event can distinguish it.
            && !matches!(a.what, What::Status(Review::Missing, _))
        {
            return Ok(rejects(a));
        }
        // A later unjudged status can have displaced the original answer.
        let origin = Origin::of_place(hub, &ANSWERS, at.seq, |m| {
            self.word(m).is_some_and(|w| {
                self.names(w.request())
                    && match w {
                        Word::Status(a) => rejects(&a),
                        Word::Refused(r) => r.retry && r.failure == "review",
                    }
            })
        })
        .await?;
        Ok(origin != Origin::GONE && at.same_place(&At::of(at.seq, Some(origin))))
    }

    /// Find the EVT of each place that an earlier version saved without it.
    async fn date(&mut self, hub: &dyn Hub, said: &Refusals, history: &History) -> Result<()> {
        if let Some(at) = self.review_rejection.take()
            && self.rejected_at(hub, said, at).await?
        {
            self.confirmed_rejection = Some(at);
        }
        if self.origins.visit.is_none() {
            self.origins.visit = history.ready_origin(hub, &self.head, self.visit).await?;
        }
        if self.origins.trigger.is_none() {
            self.origins.trigger = Origin::past_end(hub, self.trigger).await?;
        }
        if self.origins.seen.is_none() && self.seen > 0 {
            self.origins.seen = match said.ended_at(self.seen) {
                Some(r) => r.origin,
                None => Origin::past_end(hub, self.seen).await?,
            };
        }
        match &mut self.state {
            Standing::Refused(r) if r.origin.is_none() => {
                let known = said
                    .ended_at(r.seq)
                    .filter(|there| r.says((*there).clone()));
                r.origin = match known {
                    Some(there) => there.origin,
                    None => {
                        let same = |m: &Message| Refusal::read(m).is_ok_and(|there| r.says(there));
                        Some(Origin::of_place(hub, &ANSWERS, r.seq, same).await?)
                    }
                };
            }
            Standing::Denied { seq, origin, .. } if origin.is_none() => {
                *origin = Origin::past_end(hub, *seq).await?;
            }
            _ => (),
        }

        // The status as it was saved, with its EVT, tells more than the step.
        let entry = self.entry.as_ref().unwrap_or(&self.request);
        let heard = said.heard(entry).filter(|a| {
            a.seq == self.status.0 && a.pr == self.pr && a.head.as_ref() == Some(&self.head)
        });
        let known = self.origins.status.or(heard.and_then(|a| a.origin));
        self.origins.status = self
            .origin(hub, self.status.0, known, |w| self.says(w))
            .await?;

        // What the newest status found is of its EVT.
        let status = |seq| self.origins.status.filter(|_| seq == self.status.0);
        let seq = self.missing.unwrap_or(0);
        let known = self.origins.missing.or(status(seq));
        self.origins.missing = self
            .origin(hub, seq, known, |w| {
                matches!(w, Word::Status(..)) && self.names(w.request()) && w.denies()
            })
            .await?;
        let status = |seq| self.origins.status.filter(|_| seq == self.status.0);
        let seq = self.unsigned.unwrap_or(0);
        let known = self.origins.unsigned.or(status(seq));
        self.origins.unsigned = self
            .origin(hub, seq, known, |w| self.names(w.request()) && w.unsigned())
            .await?;

        // A cutoff can be older than the newest status, or of a step before.
        // An answer to a request that this step does not know proves nothing.
        let missing = self.origins.missing;
        let missing = missing.filter(|_| self.missing == Some(self.denied_at));
        self.origins.denied = self
            .origin(hub, self.denied_at, self.origins.denied.or(missing), |w| {
                self.knows(w.request()) && w.denies()
            })
            .await?;
        let unsigned = self.origins.unsigned;
        let unsigned = unsigned.filter(|_| self.unsigned == Some(self.signoff_after));
        let known = self.origins.signoff.or(unsigned);
        self.origins.signoff = self
            .origin(hub, self.signoff_after, known, |w| {
                self.knows(w.request()) && w.unsigned()
            })
            .await?;
        Ok(())
    }

    /// Whether this request is of an entry that the step stood in, its own ask
    /// or the entry of the step before.
    fn knows(&self, request: Option<&str>) -> bool {
        self.names(request)
            || request == Some(self.request.as_str())
            || (request.is_some() && request == self.prior.as_deref())
    }

    /// The EVT of this place, if it is `known` or EVT holds the same word there.
    async fn origin(
        &self,
        hub: &dyn Hub,
        seq: u64,
        known: Option<Origin>,
        same: impl Fn(&Word) -> bool,
    ) -> Result<Option<Origin>> {
        if seq == 0 || known.is_some() {
            return Ok(known);
        }
        let is = |m: &Message| self.word(m).is_some_and(|w| same(&w));
        let found = Origin::of_place(hub, &ANSWERS, seq, is).await?;
        Ok(Some(found))
    }

    /// What this event says of the step's head.
    fn word(&self, m: &Message) -> Option<Word> {
        if let Ok(r) = Refusal::read(m) {
            return (r.pr == self.pr && r.head == self.head).then_some(Word::Refused(r));
        }
        let a = crate::lander::read(m).ok()??;
        (a.pr == self.pr && a.head.as_ref() == Some(&self.head)).then_some(Word::Status(a))
    }

    /// Whether the step holds what this answer says, as its newest status. The
    /// step does not tell a finding that was not judged from one that holds. So
    /// a status that did not judge the review is never known to be the same. A
    /// review that the step saved as missing or broken at this place is, also
    /// if the signoff was not judged.
    fn says(&self, w: &Word) -> bool {
        if !self.names(w.request()) {
            return false;
        }
        let a = match w {
            Word::Refused(r) => return r.retry && w.denies() && self.denied_at >= r.seq,
            Word::Status(a) => a,
        };
        let What::Status(review, signoff) = &a.what else {
            return false;
        };
        let missing = self.missing == Some(a.seq);
        let chain = self.status.1.as_ref();
        let reviewed = match review {
            Review::Holds => self.missing.is_none() && chain.is_none() && self.denied_at == 0,
            Review::Unjudged => false,
            Review::Breaks(at) => chain == Some(at),
            Review::Missing => self.parallel_review || missing,
            Review::Failed => missing,
            Review::Wrote(wrote) => missing && wrote.iter().all(|f| self.wrote.contains(f)),
        };
        reviewed
            && match signoff {
                Signoff::Holds => self.unsigned.is_none() && self.signoff_after == 0,
                Signoff::Unjudged => self.unsigned.is_none() && (missing || chain.is_some()),
                Signoff::Missing => self.parallel_sign || self.unsigned == Some(a.seq),
            }
    }

    fn answered(&mut self, a: &Said) {
        if a.pr != self.pr || a.head.as_ref() != Some(&self.head) {
            return;
        }
        let own = self.names(a.request.as_deref());
        match &a.what {
            What::Status(review, signoff) if own && self.open() => {
                self.state = Standing::Queued;
                // The entry is ours: an older one's answer says nothing of it.
                self.entry.clone_from(&a.request);
                // Only the newest one counts, in whatever order they come.
                if !self.news(a.at()) {
                    return;
                }
                if matches!(review, Review::Unjudged)
                    || (self.parallel_review && matches!(review, Review::Missing))
                {
                    self.confirmed_rejection = self.rejected_review();
                }
                self.status = (a.seq, None);
                self.origins.status = a.origin;
                self.missing = None;
                match review {
                    Review::Holds => {
                        (self.denied_at, self.origins.denied) = (0, None);
                        self.confirmed_rejection = None;
                    }
                    // It says nothing new of the review.
                    Review::Unjudged => (),
                    Review::Missing if self.parallel_review => (),
                    // Another review mends no broken chain.
                    Review::Breaks(at) => {
                        self.status.1 = Some(at.clone());
                        self.confirmed_rejection = None;
                    }
                    Review::Missing | Review::Failed | Review::Wrote(_) => {
                        self.deny(a.at());
                        // Missing ends tentative carry. Only a failed receipt or
                        // an identified writer authorizes repeating a cleared order.
                        self.confirmed_rejection =
                            (!matches!(review, Review::Missing)).then(|| a.at());
                        self.missing = Some(a.seq);
                        self.origins.missing = a.origin;
                    }
                }
                if let Review::Wrote(wrote) = review {
                    self.wrote.extend(wrote.iter().cloned());
                }
                self.unsigned = None;
                match signoff {
                    Signoff::Holds => (self.signoff_after, self.origins.signoff) = (0, None),
                    Signoff::Unjudged => (),
                    Signoff::Missing if self.parallel_sign => (),
                    // Ask for one fresh signoff in each EVT. If the lander does
                    // not count that either, no other will help.
                    Signoff::Missing => {
                        self.unsigned = Some(a.seq);
                        self.origins.unsigned = a.origin;
                        let remade = match (a.origin, self.origins.signoff) {
                            (Some(now), Some(old)) => now.remade_since(&old),
                            _ => false,
                        };
                        if self.signoff_after == 0 || remade {
                            self.signoff_after = a.seq;
                            self.origins.signoff = a.origin;
                        }
                    }
                }
            }
            // An ask that a refusal ended was not in the queue any more.
            What::SetAside(_) if own && self.open() => {
                self.state = Standing::Dropped;
                self.entry = a.request.clone();
            }
            What::Dropped(_)
                if own && !matches!(self.state, Standing::Landed(_) | Standing::Closed(_)) =>
            {
                self.state = Standing::Dropped;
                // The queue can list it a while longer. It is no new entry.
                self.entry = a.request.clone();
            }
            _ => (),
        }
    }

    pub(super) fn refused(&mut self, r: &Refusal) {
        if !self.open() || r.pr != self.pr || r.head != self.head || !self.names(Some(&r.request)) {
            return;
        }
        // The lander keeps an ask that it will try again.
        if !r.retry {
            return self.end(r);
        }
        self.state = Standing::Queued;
        // An older one says nothing against the newest status.
        if r.failure == "review" && self.news(r.at()) {
            self.deny(r.at());
            self.confirmed_rejection = Some(r.at());
            self.status.0 = r.seq;
            self.origins.status = r.origin;
        }
    }

    /// This answer ended the entry that the step stands in.
    fn end(&mut self, r: &Refusal) {
        if r.failure == "review" {
            self.deny(r.at());
        }
        self.entry = Some(r.request.clone());
        self.unrun.due = None;
        self.state = Standing::Refused(r.clone());
    }

    /// The answer that says that the gate was not run.
    fn unrun(&self) -> Option<&Refusal> {
        match &self.state {
            Standing::Refused(r) if r.failure == "build_not_run" => Some(r),
            _ => None,
        }
    }

    /// Whether this answer ended an entry that the step did not know. A reply
    /// that names no entry (#3389) leaves it to this answer to name the one
    /// that our ask joined. A console can also have asked again since our own
    /// ask ended.
    fn missed(&self, r: &Refusal) -> bool {
        let since = |at: At| r.at().newer(&at);
        since(self.seen_at())
            && match &self.state {
                Standing::Queued => self.entry.is_none(),
                Standing::Refused(old) => since(old.at()),
                Standing::Denied { seq, origin, .. } => since(At {
                    seq: *seq,
                    origin: *origin,
                }),
                _ => false,
            }
    }

    /// Whether this answer is of another entry than the step's, which has
    /// replaced it. The head's fault is then for the newer entry to find.
    fn replaced(&self, r: &Refusal) -> bool {
        !self.names(Some(&r.request))
            && match &self.state {
                Standing::Asking | Standing::Queued => true,
                Standing::Refused(newer) => newer.at().newer(&r.at()),
                // The lander did not take the newer one, which says nothing more
                // of the older.
                Standing::Denied { seq, origin, .. } => {
                    let (seq, origin) = (*seq, *origin);
                    !r.at().newer(&At { seq, origin })
                }
                _ => false,
            }
    }

    /// Keep how the change ended, for the closure that follows a landing.
    pub(super) fn ended(&mut self, at: u64, landing: Option<&crate::events::Landing>) {
        let landed = landing.is_some_and(|l| l.pr == Some(self.pr) && l.head == self.head);
        self.state = if landed {
            Standing::Landed(at)
        } else {
            Standing::Closed(at)
        };
    }

    /// Whether something that this answer lacked has since arrived.
    fn renewed(&self, ask: &Ask<'_>) -> bool {
        if let Standing::Refused(r) = &self.state
            && let Some(wait) = ask.group.filter(|w| w.at == r.at())
        {
            return wait.released;
        }
        let (newest, main) = (ask.newest, ask.main);
        // One renewal when the proof that stopped this ask drops out.
        // The replacement saves the effective requirements, including waivers.
        if let Standing::Refused(r) = &self.state {
            let relaxed = match (r.kind.as_str(), r.failure.as_str()) {
                ("CONFLICT", _) => !self.without_merges && !ask.join.merges,
                ("HOLD", _) => !self.without_hold && !ask.join.hold,
                (_, "review") => !self.parallel_review && !ask.join.review,
                (_, "findings") => !self.without_findings && !ask.join.findings,
                _ => false,
            };
            if relaxed {
                return true;
            }
            if r.fault() == Some(refusal::Fault::Conflict) && ask.join.merges {
                return r.outdated(ask.known);
            }
        }
        if self.wanted.is_some() && self.ended_by_lander() {
            return true;
        }
        let moved = |old: &Option<String>| main.is_some() && main != old.as_deref();
        match &self.state {
            // The time renews a gate that was not run (#3908), and so does a
            // Ready of this head or another `main`. Only the lander's refusal
            // sets that time: a listed ask can be dropped before a renewal
            // reaches the lander.
            Standing::Refused(r) if r.failure == "build_not_run" => {
                let due = self.unrun.done < ask.limits.tries
                    && self.unrun.due.is_some_and(|at| at <= ask.now);
                due || ask.ready.newer(&r.at()) || (r.main.is_some() && r.outdated(ask.known))
            }
            // One found on an older `main` went back to nobody, so it needs a
            // fresh gate. Else a new head mends an author's fault. A Ready after
            // a failed gate says that its fault was elsewhere (#6624).
            Standing::Refused(r) if r.fault().is_some() => {
                let gate = r.fault() == Some(refusal::Fault::Gate);
                r.outdated(ask.known) || (gate && ask.ready.newer(&r.at()))
            }
            Standing::Refused(r) if waits(r) => {
                (r.main.is_some() && moved(&r.main))
                    || (r.failure == "review" && newest.newer(&r.at()))
            }
            Standing::Refused(r) => newest.newer(&r.at()),
            Standing::Denied {
                seq, origin, main, ..
            } => {
                let (seq, origin) = (*seq, *origin);
                newest.newer(&At { seq, origin }) || moved(main)
            }
            // The operator's word holds for this head.
            Standing::Dropped => false,
            Standing::Asking | Standing::Queued | Standing::Landed(_) | Standing::Closed(_) => {
                false
            }
        }
    }

    /// Whether the lander's answer ended the ask, and no operator's drop.
    fn ended_by_lander(&self) -> bool {
        matches!(self.state, Standing::Refused(_) | Standing::Denied { .. })
    }

    /// An ask that no evidence, time or author will move on. A `dropped`
    /// head has an operator's drop of any of its entries.
    fn attention(&self, t: &Task, ask: &Ask<'_>, dropped: bool) -> Option<String> {
        let since =
            |seq: Option<u64>, origin| seq.is_some_and(|seq| At { seq, origin }.newer(&ask.newest));
        match &self.state {
            Standing::Queued if dropped && self.listed_ours() => Some(format!(
                "an operator dropped this head, but our land ask {} went out before that was known and is in the lander's queue: drop it too",
                self.request
            )),
            Standing::Queued => self.broken().or_else(|| {
                // The review holds here on evidence that the lander had.
                since(self.missing, self.origins.missing).then(|| {
                    "the lander finds no review that counts, but the review holds here: compare the landing settings of both".into()
                })
            }).or_else(|| {
                // The owner's word reaches the lander alone.
                let owner = ask.change.assessment.bar == Some(Bar::Owner);
                (!owner && since(self.unsigned, self.origins.unsigned)).then(|| {
                    "the lander finds no signoff that counts, but the signoff holds here: compare the landing settings of both".into()
                })
            }),
            Standing::Refused(r) if r.failure == "build_not_run" => {
                let over = self.unrun.done >= ask.limits.tries && !self.unrun.known;
                over.then(|| self.never_ran(t, r))
            }
            Standing::Denied { reason, .. } => Some(format!("land ask not taken: {reason}")),
            Standing::Refused(r)
                if r.fault().is_none()
                    && !(waits(r) && r.main.is_some()) =>
            {
                Some(format!(
                    "land refused ({} {}): {}",
                    r.failure, r.kind, r.line
                ))
            }
            _ => None,
        }
    }

    /// What the controller is told once no more tries are left.
    fn never_ran(&self, t: &Task, r: &Refusal) -> String {
        let work = match r.ids.iter().map(String::as_str).collect::<Vec<_>>() {
            ids if ids.is_empty() => "the builder refused its request".to_owned(),
            ids => ids.join(", "),
        };
        let done = self.unrun.done;
        format!(
            "the gate was not run and nothing runs now ({work}): {}. It was asked for again {done} \
             times. Once the cause is gone: hgl-ai coordinator override step {}#{} land --reason TEXT",
            r.line, t.repo, t.issue
        )
    }

    /// Whether the entry that the step stands in is of its own request.
    fn listed_ours(&self) -> bool {
        self.entry.as_ref() == Some(&self.request)
    }

    /// Why no review can help, by the newest status of the listed ask.
    fn broken(&self) -> Option<String> {
        let at = self.status.1.as_ref();
        at.filter(|_| matches!(self.state, Standing::Queued))
            .map(|at| {
                format!("the lander cannot tell who wrote the change: its turns break at {at}")
            })
    }

    fn about(&self, t: &Task) -> About {
        About {
            repo: Some(t.repo.clone()),
            issue: Some(t.issue),
            pr: Some(self.pr),
            head: Some(self.head.clone()),
            ..Default::default()
        }
    }

    fn event(&self, t: &Task, id: &str, rule: &str, body: [&str; 3]) -> Draft {
        let [action, state, reason] = body;
        let mut body = json!({"trigger":self.trigger,"action":action,"rule":rule,"state":state,
            "to":null,"candidates":[],"reason":reason});
        if let Some(old) = &self.supersedes {
            body["supersedes"] = json!(old);
        }
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(id)
            .about(self.about(t))
    }

    fn decision(&self, t: &Task) -> Draft {
        let mut reason = format!("rules r{}: {}", self.revision.0, self.reason);
        if let Some(asked) = &self.asked {
            reason += &format!("; the operator: {}", asked.reason);
        }
        let mut event = self.event(t, &self.id, "ready-review", ["land", "applied", &reason]);
        if let Some(asked) = &self.asked {
            asked.mark(&mut event.body);
        }
        event
    }

    /// The operator's drop, as the decision in force at this head. It
    /// supersedes the step's own decision, if that was `shown`.
    fn withdrawn(&self, t: &Task, shown: bool) -> Draft {
        let reason = "the operator dropped the land ask: it waits for a new head";
        let id = format!("drop-{}", self.id);
        let mut event = self.event(t, &id, "land-dropped", ["park", "not-acted", reason]);
        if shown {
            event.body["supersedes"] = json!(self.id);
        }
        event
    }

    fn ask(&self, t: &Task) -> Draft {
        let mut body = json!({});
        if let Some(rule) = &self.rule {
            body["rule"] = json!(rule);
        }
        if let Some(life) = self.life {
            body["life"] = json!(life);
        }
        Draft::new("req.lander.land", body)
            .id(&self.request)
            .about(About {
                step: Some(self.id.clone()),
                ..self.about(t)
            })
    }
}

/// Another landing or a moved `main` ends this wait, and no evidence does.
/// Without the `main` that the lander saw, no move can be told.
fn waits(r: &Refusal) -> bool {
    matches!(r.kind.as_str(), "WAIT" | "BEHIND") || r.failure == "stacked"
}

/// Judge what the lander could count (#2409): a receipt that `main` or a
/// merge of `main` has since passed may still carry. Only the lander can
/// establish it, so ask first and review again where it names the review.
pub(super) fn reviewed(
    doc: Option<&PolicyDoc>,
    facts: &Checked<'_>,
    tuning: &Tuning,
    held: &Held,
    require_clear: bool,
) -> bool {
    match doc {
        // Review policy and the independent no-finding proof.
        _ if facts.conflict || (require_clear && facts.open_finding.is_some()) => false,
        Some(doc) => judge_held(Ok(doc), &facts.change, &facts.receipts, tuning, held).holds(),
        None => true,
    }
}

/// The earlier head whose review [`reviewed`] goes by, where this one only mends its
/// small findings.
pub(super) fn mended(
    doc: Option<&PolicyDoc>,
    facts: &Checked<'_>,
    tuning: &Tuning,
    held: &Held,
) -> Option<String> {
    let judged = judge_held(Ok(doc?), &facts.change, &facts.receipts, tuning, held);
    let Outcome::Holds { stages, .. } = judged.outcome else {
        return None;
    };
    let taken: Vec<_> = stages.iter().map(|s| s.seq).collect();
    facts.mended(&taken).map(str::to_owned)
}

/// What a person reads of such a review.
fn says_mended(head: &str) -> String {
    format!("reviewed at {head}, small points mended since")
}

/// A change eligible to join under the current rules.
pub(super) struct Ask<'a> {
    pub group: Option<&'a group::Wait>,
    pub change: &'a Candidate,
    pub join: join::Join,
    /// What [`mended`] found.
    pub mended: Option<String>,
    /// The Ready that it rests on.
    pub ready: At,
    /// The newest place of that Ready, the review and the signoff.
    pub newest: At,
    pub rules: Revision,
    pub main: Option<&'a str>,
    /// The newest `main` that a lander event named, and its place.
    pub known: Option<(At, &'a str)>,
    pub limits: Limits,
    pub now: Time,
}

impl routing::Routing {
    /// The current land ask's last rejection of review evidence.
    pub(super) fn review_rejected(&self, now: Option<&Visit>) -> Option<At> {
        self.step(now)?.rejected_review()
    }

    /// Take the lander's word on an ask.
    pub(super) fn answered(&mut self, a: &Said) {
        if let Some(land) = &mut self.land {
            land.answered(a);
        }
    }

    /// The request of the step, with the place of the Ready that it rests on.
    pub(super) async fn own_ask(
        &self,
        hub: &dyn Hub,
        history: &History,
    ) -> Result<Option<(String, At)>> {
        let Some(land) = &self.land else {
            return Ok(None);
        };
        let mut at = land.visit_at();
        if at.origin.is_none() {
            at.origin = history.ready_origin(hub, &land.head, at.seq).await?;
        }
        Ok(Some((land.request.clone(), at)))
    }

    /// See `Row::date`.
    pub(super) async fn date(
        &mut self,
        hub: &dyn Hub,
        task: &Task,
        said: &Refusals,
        history: &History,
        proofs: &Proofs,
    ) -> Result<()> {
        self.date_orders(hub, task, history, proofs).await?;
        match &mut self.land {
            Some(land) => land.date(hub, said, history).await,
            None => Ok(()),
        }
    }

    /// The families that wrote this head by the lander's account.
    pub(super) fn wrote(&self, now: Option<&Visit>) -> BTreeSet<String> {
        self.step(now)
            .map_or_else(BTreeSet::new, |l| l.wrote.clone())
    }

    /// Receipts through this place cannot stand on a possible carry.
    pub(super) fn denied(&self, now: Option<&Visit>) -> At {
        self.step(now)
            .map_or_else(At::default, Land::denied_through)
    }

    /// Signoffs through this place did not count for the lander.
    pub(super) fn signoff_after(&self, now: Option<&Visit>) -> At {
        self.step(now)
            .map_or_else(At::default, Land::unsigned_through)
    }

    /// Why another review of this visit cannot help.
    pub(super) fn broken(&self, now: Option<&Visit>) -> Option<String> {
        self.step(now)?.broken()
    }

    /// Why the change waits for the controller, when no step can renew it.
    pub(super) fn attention(
        &self,
        t: &Task,
        ask: &Ask<'_>,
        now: Option<&Visit>,
        dropped: bool,
    ) -> Option<String> {
        self.step(now)
            .filter(|l| !l.renewed(ask))?
            .attention(t, ask, dropped)
    }

    /// Whether this request of the operator is the step's, or is to become the
    /// next one's.
    pub(super) fn lands_by(&self, request: &str) -> bool {
        let pass = self.pass.as_ref();
        if pass.is_some_and(|p| p.land && p.asked.request == request) {
            return true;
        }
        self.land.as_ref().is_some_and(|l| {
            let by = [&l.asked, &l.wanted];
            by.into_iter().flatten().any(|a| a.request == request)
        })
    }

    /// The Ready that the step of this visit rests on.
    pub(super) fn rests_on(&self, now: &Visit) -> Option<At> {
        self.step(Some(now)).map(Land::visit_at)
    }

    /// Whether a landing of this visit that the operator asked for has yet to
    /// reach the lander.
    pub(super) fn lands_by_step(&self, now: Option<&Visit>) -> bool {
        let step = self.step(now);
        let asking = |l: &Land| matches!(l.state, Standing::Asking);
        let pass = self.pass.as_ref().zip(now);
        pass.is_some_and(|(p, now)| p.land && p.covers(now) && step.is_none_or(asking))
            || step.is_some_and(|l| l.wanted.is_some() || (l.asked.is_some() && asking(l)))
    }

    /// Let the operator's word renew the step of this visit, or say what
    /// stands in the way.
    pub(super) fn want_landing(
        &mut self,
        now: &Visit,
        dropped: bool,
        asked: AskedBy,
        held: bool,
    ) -> Result<(), &'static str> {
        let land = self.land.as_mut().filter(|l| l.covers(now));
        // A question to the owner keeps the first ask back, and each new try of
        // one that has no answer.
        let back = land
            .as_ref()
            .is_none_or(|l| matches!(l.state, Standing::Asking));
        if held && back {
            if dropped {
                return Err("the operator dropped this head: it waits for a new one");
            }
            self.pass = Some(Box::new(routing::Pass {
                asked,
                land: true,
                pr: now.pr,
                head: now.head.clone(),
                why: None,
            }));
            return Ok(());
        }
        let Some(land) = land else {
            return Err(
                "no landing was asked for at this head yet: it goes out by itself once \
                 the join requirements hold",
            );
        };
        match &land.state {
            _ if dropped => Err("the operator dropped this head: it waits for a new one"),
            Standing::Dropped => Err("the operator dropped this head: it waits for a new one"),
            Standing::Asking => Err("its landing is asked for, and the lander has yet to answer"),
            Standing::Queued => {
                Err("its landing is asked for and waits in the queue of the lander")
            }
            Standing::Landed(_) | Standing::Closed(_) => Err("the change is over"),
            Standing::Refused(r) if r.fault() == Some(refusal::Fault::Gate) => Err(
                "its gate failed or it conflicts with main: it waits for a new head, or \
                     after a failed gate for one more Ready",
            ),
            Standing::Refused(_) | Standing::Denied { .. } => {
                land.wanted = Some(asked);
                Ok(())
            }
        }
    }

    /// The member of the landing group that the refused step of this visit
    /// waits for. No request of the operator renews the step before it leaves.
    pub(super) fn group_wait(&self, now: Option<&Visit>) -> Option<&group::Wait> {
        let Standing::Refused(r) = &self.step(now)?.state else {
            return None;
        };
        let wait = self.group.as_deref()?;
        (wait.at == r.at() && !wait.released).then_some(wait)
    }

    /// Take back a request that made no step. True if it was open still.
    pub(super) fn unwanted(&mut self, request: &str, now: Option<&Visit>) -> bool {
        let begun = self.step(now).is_some();
        let pass = |p: &mut Box<routing::Pass>| p.land && p.asked.request == request;
        if !begun && self.pass.take_if(pass).is_some() {
            return true;
        }
        let land = self.land.as_mut();
        land.is_some_and(|l| l.wanted.take_if(|a| a.request == request).is_some())
    }

    /// Whether the refused gate has an escalation order saved with it.
    pub(super) fn unrun_told(&self, now: &Visit) -> Option<bool> {
        let land = self.step(Some(now))?;
        land.unrun().map(|_| land.unrun.told)
    }

    /// Save the escalation marker with its order, before delivery.
    pub(super) fn told_controller(&mut self) {
        if let Some(land) = &mut self.land {
            land.unrun.told = true;
        }
    }

    /// Whether a newer entry than the one this answer ended is in force.
    pub(super) fn replaced(&self, now: &Visit, r: &Refusal) -> bool {
        self.step(Some(now)).is_some_and(|l| l.replaced(r))
    }

    /// The saved push can prove an operator entry before we see it or
    /// after it has left the queue. An open step can contradict that proof.
    pub(super) fn train_entry<'a>(
        &'a self,
        now: &Visit,
        created: Time,
        after: u64,
        proved: Option<&'a str>,
    ) -> Option<&'a str> {
        let Some(land) = self.step(Some(now)).filter(|l| l.open()) else {
            return proved;
        };
        // A later step can join the very entry proved by the push.
        // Only a different confirmed entry contradicts that request.
        if let Some(id) = proved {
            return land
                .entry
                .as_deref()
                .is_none_or(|entry| entry == id)
                .then_some(id);
        }
        // Without request proof, both the step and any adopted entry
        // must already have been known at the bound.
        let bound = At {
            seq: after,
            origin: Some(Origin::of(created)),
        };
        if land.visit_at().newer(&bound) || land.trigger_at().newer(&bound) {
            return None;
        }
        let entry = land.entry.as_ref().unwrap_or(&land.request);
        let seen = land
            .entry_seen
            .is_some_and(|(evt, at)| evt == created && at <= after);
        (entry == &land.request || seen).then_some(entry)
    }

    /// Whether the land step of this visit waits for a moved `main`.
    pub(super) fn land_waits_for_main(&self, now: &Visit) -> bool {
        self.step(Some(now)).is_some_and(Land::ended_by_lander)
    }

    /// Pull request number when this visit's refused land step waits for `main` to move.
    pub(super) fn land_waits_for_main_move(&self, now: &Visit) -> Option<u64> {
        let land = self.step(Some(now))?;
        match &land.state {
            // A gate that was not run waits for its time, whatever kind it has.
            Standing::Refused(r)
                if waits(r) && r.main.is_some() && r.failure != "build_not_run" =>
            {
                Some(land.pr())
            }
            _ => None,
        }
    }

    /// Why this visit's land step ended for good, where nothing more is due or said.
    pub(super) fn land_dead_end(&self, now: &Visit) -> Option<DeadEnd> {
        let land = self.step(Some(now))?;
        if matches!(land.state, Standing::Dropped) {
            return Some(DeadEnd::Dropped);
        }
        let told = land.unrun.told || land.unrun.known;
        (land.unrun().is_some() && told && land.unrun.due.is_none()).then_some(DeadEnd::NotRun)
    }

    /// The land step of this visit.
    fn step(&self, now: Option<&Visit>) -> Option<&Land> {
        self.land
            .as_deref()
            .filter(|l| now.is_some_and(|v| l.covers(v)))
    }
}

impl Handling<'_> {
    /// Record an operator's drop once, whatever else the change waits for.
    pub(super) async fn show_drop(&self, hub: &dyn Hub, row: &Row) -> Result<()> {
        if let Some(land) = &row.routing.land
            && matches!(land.state, Standing::Dropped)
        {
            let shown = self.kept.has_record(hub, &land.id).await?;
            let event = land.withdrawn(&row.task, shown);
            if self.kept.on_record(hub, &event).await?.is_none() {
                self.kept.publish(hub, event).await?;
            }
        }
        Ok(())
    }

    /// Follow the lander's queue to the entry that the step stands in,
    /// before anything rests on it. An entry that somebody else made can
    /// replace the step's, and one that has ended unseen is told by its
    /// answer alone. A dropped step is followed too: a request of ours that
    /// was on its way at the drop can still make an entry (#3384), and so can
    /// the operator. True if the row changed.
    pub(super) async fn follow(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        now: &Visit,
        listed: Option<Entry>,
    ) -> Result<bool> {
        let issue = row.task.issue;
        let Some(land) = row.routing.land.as_mut().filter(|l| {
            l.covers(now) && !matches!(l.state, Standing::Landed(_) | Standing::Closed(_))
        }) else {
            return Ok(false);
        };
        // The answer to the entry can have come before the step knew it.
        let mut changed = false;
        let drops = row.refusals.drops(now, issue);
        if let Some(entry) = &land.entry
            && match land.state {
                Standing::Queued => true,
                // Set aside, and then its refusal came: that is what ended it.
                // A plain drop holds, whatever comes after it.
                Standing::Dropped => drops.is_empty() && row.refusals.only_set_aside(entry),
                _ => false,
            }
            && let Some(r) = row.refusals.ended(now, entry)
        {
            land.end(r);
            changed = true;
        }
        match listed {
            Some(e) if e.live(&row.refusals, now, &drops) => {
                if land.other(&e.request) {
                    land.adopt(hub, e.request, &row.refusals).await?;
                    changed = true;
                }
            }
            // A drop ends the step that has no entry (#3308).
            None if drops.is_empty() => match row.refusals.last(now, issue) {
                Some(r) if land.missed(r) => {
                    land.end(r);
                    changed = true;
                }
                _ => (),
            },
            _ => (),
        }
        Ok(changed)
    }

    /// A new step for this change, in place of the one that `same` ended.
    async fn begin(
        &self,
        hub: &dyn Hub,
        row: &Row,
        at: (At, Revision),
        ask: &Ask<'_>,
        same: Option<&Land>,
    ) -> Result<Box<Land>> {
        let c = ask.change;
        let supersedes = match &row.routing.land {
            Some(l) if self.kept.has_record(hub, &l.id).await? => Some(l.id.clone()),
            Some(l) => l.supersedes.clone(),
            None => None,
        };
        let now = row.review.visit().context("missing visit")?;
        let last = row.refusals.last(&now, row.task.issue);
        let (from, rev) = at;
        let trigger = from.seq;
        let mut reason = format!("Ready at {}, tier {}", c.ready_at, c.assessment.tier);
        if let Some(head) = &ask.mended {
            reason += &format!("; {}", says_mended(head));
        }
        Ok(Box::new(Land {
            id: format!(
                "land-{trigger}-{}-{}",
                rev.0,
                crate::review::scope(&row.task)
            ),
            trigger,
            visit: c.ready_at,
            pr: c.pr,
            head: c.head.clone(),
            revision: ask.rules,
            reason,
            mended: ask.mended.clone(),
            supersedes,
            request: new_id(),
            life: row.life(),
            rule: ask.join.rule.clone(),
            parallel_review: !ask.join.review,
            parallel_sign: !ask.join.sign,
            without_merges: !ask.join.merges,
            without_findings: !ask.join.findings,
            without_hold: !ask.join.hold,
            entry: None,
            entry_seen: None,
            prior: same
                .filter(|l| matches!(l.state, Standing::Refused(_)))
                .map(|l| l.entry.clone().unwrap_or_else(|| l.request.clone())),
            denied_at: same.map_or(0, |l| l.denied_at),
            confirmed_rejection: None,
            review_rejection: None,
            wrote: same.map_or_else(BTreeSet::new, |l| l.wrote.clone()),
            status: (0, None),
            missing: None,
            unsigned: None,
            signoff_after: same.map_or(0, |l| l.signoff_after),
            origins: Origins {
                denied: same.and_then(|l| l.origins.denied),
                signoff: same.and_then(|l| l.origins.signoff),
                seen: last.and_then(|r| r.origin),
                trigger: from.origin,
                visit: ask.ready.origin,
                ..Origins::default()
            },
            seen: last.map_or(0, |r| r.seq),
            fault: None,
            unrun: match same.and_then(|l| Some((l, l.unrun()?))) {
                // A new Ready and the operator's word begin the count anew.
                Some((l, r)) if l.wanted.is_none() && !ask.ready.newer(&r.at()) => Unrun {
                    done: l.unrun.done + 1,
                    known: l.unrun.known || l.unrun.told,
                    ..Unrun::default()
                },
                _ => Unrun::default(),
            },
            asked: same.and_then(|l| l.wanted.clone()).or_else(|| {
                let pass = row.routing.pass.as_ref();
                let pass = pass.filter(|p| p.land && p.covers(&now));
                pass.map(|p| p.asked.clone())
            }),
            wanted: None,
            state: Standing::Asking,
        }))
    }

    /// Take the change's one ask as far as the lander's record allows. A
    /// lander that does not answer is no error: the step stays at `Asking`,
    /// and every other task goes on (#3407).
    pub(super) async fn land(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        mut rev: Revision,
        trigger: u64,
        ask: &Ask<'_>,
    ) -> Result<Asked> {
        let (task, c) = (j.row.task.clone(), ask.change);
        let now = j.row.review.visit().context("missing visit")?;
        // The lander's record comes before our memory of what we asked.
        let entry = listed(hub, &task, c.pr, &c.head).await?;
        let from = self.place_of(hub, trigger).await?;
        let mut fresh = false;
        let mut same = j.row.routing.land.clone().filter(|l| l.covers(&now));
        // An entry that somebody else made can have ended before any step
        // stood in it. Its answer counts as if the step had.
        if same.is_none()
            && let Some(last) = j.row.refusals.last(&now, task.issue)
            && entry.as_ref().is_none_or(|e| e.request == last.request)
        {
            let mut found = self.begin(hub, &j.row, (from, rev), ask, None).await?;
            // This external entry predates our first decision. Its refusal
            // proves that the blocking requirement applied then. Only the
            // replacement should inherit today's omissions and waivers.
            found.parallel_review = false;
            found.without_merges = false;
            found.without_hold = false;
            found.without_findings = false;
            found.end(last);
            // The operator's word renews it at once.
            found.wanted = found.asked.take();
            fresh = true;
            same = Some(found);
        }
        let mut land = match same {
            Some(l) if !l.renewed(ask) => l,
            old => {
                let at = (from, rev);
                let next = self.begin(hub, &j.row, at, ask, old.as_deref()).await?;
                fresh = true;
                next
            }
        };
        // The operator's word can come before the step, or before the step
        // knows its entry. Then it is the step's end, and nothing is asked.
        let drops = j.row.refusals.drops(&now, task.issue);
        if land.dropped_by(&drops, entry.as_ref()) {
            land.state = Standing::Dropped;
            // A refusal of that entry can still follow its set-aside.
            if land.entry.as_ref().is_none_or(|e| !drops.contains(e)) {
                land.entry = drops.first().cloned();
            }
            put(hub, j, &land, rev).await?;
            self.show_drop(hub, &j.row).await?;
            return Ok(Asked::Settled);
        }
        // Save what the queue shows with the step, before anything is sent.
        // A drop can empty the queue before a replay reads it again.
        let met = match &entry {
            // One whose answer is on record has only yet to leave the queue.
            Some(entry) if land.open() && j.row.refusals.ended(&now, &entry.request).is_none() => {
                land.meet(hub, entry, ask, from, &j.row.refusals).await?
            }
            _ => None,
        };
        if fresh || met.is_some() {
            rev = put(hub, j, &land, rev).await?;
        }
        // Our own entry cannot be meant to follow a drop. Say so at once.
        let changed = met.is_some_and(|new| new || (!drops.is_empty() && land.listed_ours()));
        if !land.open() {
            if let Standing::Refused(r) = &land.state
                && let Some(wait) = ask.group.filter(|w| w.at == r.at() && !w.released)
            {
                return Ok(Asked::Later(
                    wait.park(hub, &task, self.tuning.get().land_retry_seconds)
                        .await?,
                ));
            }
            if changed || fresh {
                return Ok(Asked::Changed);
            }
            return Box::pin(self.unrun(hub, j, land, rev, ask)).await;
        }
        if self
            .kept
            .on_record(hub, &land.decision(&task))
            .await?
            .is_none()
        {
            if !j.fresh() {
                self.reading.end();
                return Ok(Asked::Changed);
            }
            // Labels and time can change the selected row or its waivers
            // without a rules edit. Freeze the body only at publication.
            if land.revision != ask.rules
                || land.rule != ask.join.rule
                || land.parallel_review == ask.join.review
                || land.parallel_sign == ask.join.sign
                || land.without_merges == ask.join.merges
                || land.without_findings == ask.join.findings
                || land.without_hold == ask.join.hold
            {
                land.revision = ask.rules;
                land.rule.clone_from(&ask.join.rule);
                land.parallel_review = !ask.join.review;
                land.parallel_sign = !ask.join.sign;
                land.without_merges = !ask.join.merges;
                land.without_findings = !ask.join.findings;
                land.without_hold = !ask.join.hold;
                rev = put(hub, j, &land, rev).await?;
            }
            unchanged(hub, &self.reading, &task, ask.rules, rev).await?;
            self.kept.publish(hub, land.decision(&task)).await?;
        }
        if !matches!(land.state, Standing::Asking) {
            return Ok(Asked::told(changed));
        }
        let tuning = self.tuning.get();
        let clock = hub.clock();
        // The lander judges the change when it takes the ask, so an old one
        // lands nothing unproved.
        let valid = chrono::Duration::seconds(tuning.land_valid_seconds as i64);
        let due = || clock.now() + chrono::Duration::seconds(tuning.land_retry_seconds as i64);
        // The refusal that ended the last ask has yet to take it out of the
        // queue.
        if entry.is_some() {
            return Ok(Asked::Later(Later::Record(due())));
        }
        if let Some(fault) = land.fault.as_ref().filter(|f| f.due > clock.now()) {
            return Ok(Asked::Later(fault.later()));
        }
        if let Some(at) = crate::again::quiet(&crate::again::LAND, hub, Some(&task.repo)).await? {
            return Ok(Asked::Later(Later::Held(at)));
        }
        if !j.fresh() {
            self.reading.end();
            return Ok(Asked::Changed);
        }
        let wait = std::time::Duration::from_secs(tuning.land_ask_seconds as u64);
        unchanged(hub, &self.reading, &task, ask.rules, rev).await?;
        let sent = clock.now();
        if ask.join.until.is_some_and(|end| sent >= end) {
            return Ok(Asked::Changed);
        }
        let answer = tokio::select! {
            biased;
            answer = hub.request(land.ask(&task), sent + valid) => Some(answer),
            () = clock.until(sent + wait) => None,
        };
        // As after `Reading::ask`: anything can have changed during the wait.
        self.reading.end();
        let answer = answer.transpose()?;
        let faults = land.fault.take().map_or(0, |f| f.times);
        let Some(Answer::Reply(answer)) = answer else {
            if faults > 0 {
                put(hub, j, &land, rev).await?;
            }
            return Ok(Asked::Later(Later::Unanswered(due())));
        };
        let (reply_id, reply) = Reply::of(&answer.body).context("invalid lander reply")?;
        ensure!(land.request == reply_id, "land reply id mismatch");
        match reply.state {
            State::Done | State::Accepted => {
                land.state = Standing::Queued;
                // Another request can have made the entry first. The reply
                // names it, since the queue's view can still be owed (#3389).
                let named = reply.value.as_ref().and_then(|v| v["request"].as_str());
                let entry = match named {
                    Some(request) => Some(request.to_owned()),
                    None => listed(hub, &task, c.pr, &c.head)
                        .await?
                        .filter(|e| e.live(&j.row.refusals, &now, &drops))
                        .map(|e| e.request),
                };
                let mut changed = false;
                if let Some(entry) = entry {
                    changed = land.adopt(hub, entry.clone(), &j.row.refusals).await?;
                    if let Some(r) = j.row.refusals.ended(&now, &entry) {
                        land.end(r);
                        changed = true;
                    }
                }
                put(hub, j, &land, rev).await?;
                Ok(Asked::told(changed))
            }
            // It answers an earlier try. The one just sent can still be taken.
            State::Refused if late(&reply) => {
                if faults > 0 {
                    put(hub, j, &land, rev).await?;
                }
                Ok(Asked::Later(Later::Waiting(
                    due(),
                    land.request.clone(),
                    "late lander reply",
                )))
            }
            // The fault is the lander's own, and it did not take the ask. It
            // keeps this answer to the id, so the next try has another (#3407).
            // A drop meanwhile holds: the lander keeps it too (#3384). An
            // earlier copy can still be taken, so `asked` knows every try.
            State::Refused if again(&reply) => {
                land.request = crate::refusal::next_try(&land.request);
                let fault = Fault {
                    due: due(),
                    times: faults + 1,
                };
                let later = fault.later();
                land.fault = Some(fault);
                put(hub, j, &land, rev).await?;
                Ok(Asked::Later(later))
            }
            State::Refused => {
                let reason = reply.reason.unwrap_or_default();
                let reason = crate::redact::single_line(&reason, tuning.lander_text_bytes);
                land.denied(ask, from, reason);
                put(hub, j, &land, rev).await?;
                Ok(Asked::Changed)
            }
        }
    }

    /// Set the time of the next step of one whose gate was not run, and say
    /// once that nothing runs until then (#3908).
    async fn unrun(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        mut land: Box<Land>,
        rev: Revision,
        ask: &Ask<'_>,
    ) -> Result<Asked> {
        let Some(r) = land.unrun().cloned() else {
            return Ok(Asked::Settled);
        };
        let done = land.unrun.done;
        let Some(next) = ask.limits.due(ask.now, done) else {
            return Ok(Asked::Settled);
        };
        let due = match land.unrun.due {
            Some(due) => due,
            None => {
                land.unrun.due = Some(next);
                put(hub, j, &land, rev).await?;
                next
            }
        };
        let what = format!("the gate was not run ({})", r.line);
        let why = ask.limits.waits(&what, due, done);
        crate::wake::not_run(hub, &j.row.task, r.seq, why).await?;
        Ok(Asked::Later(Later::NotRun(due)))
    }
}

impl Land {
    /// Whether one of these drops of the head's entries ends the step. An
    /// entry that was made after the drop stands, and so does the step in it.
    /// The lander can refuse our request for a drop that comes here later.
    fn dropped_by(&self, drops: &BTreeSet<String>, listed: Option<&Entry>) -> bool {
        let denied = matches!(self.state, Standing::Denied { .. });
        if drops.is_empty() || !(self.open() || denied) {
            return false;
        }
        match listed {
            Some(e) if drops.contains(&e.request) => true,
            Some(e) if e.task.is_none() && self.prior.as_ref() != Some(&e.request) => false,
            _ => self.entry.as_ref().is_none_or(|e| drops.contains(e)),
        }
    }

    /// Whether this listed entry is new to the step, and not the ended one
    /// that has yet to leave the queue.
    fn other(&self, request: &str) -> bool {
        [&self.entry, &self.prior]
            .into_iter()
            .all(|known| known.as_deref() != Some(request))
    }

    /// Take in the entry that the lander's queue shows for this head. `None`
    /// if it is known, or is the ended one that has yet to leave. True if it
    /// can change the route.
    async fn meet(
        &mut self,
        hub: &dyn Hub,
        e: &Entry,
        ask: &Ask<'_>,
        trigger: At,
        said: &Refusals,
    ) -> Result<Option<bool>> {
        let asking = matches!(self.state, Standing::Asking);
        if let Some(other) = &e.task {
            return Ok(asking.then(|| {
                let reason = format!("the lander's queue holds this head for {other}");
                self.denied(ask, trigger, reason);
                true
            }));
        }
        if !self.other(&e.request) {
            return Ok(None);
        }
        self.adopt(hub, e.request.clone(), said).await.map(Some)
    }

    /// The step stands in this entry of the lander's queue. True if a status
    /// that came before says something new of the review.
    async fn adopt(&mut self, hub: &dyn Hub, request: String, said: &Refusals) -> Result<bool> {
        let said = said.heard(&request);
        if !self.names(Some(&request)) {
            // The routing trigger can be a replay. Date the observation
            // after reading the queue or the reply that named this entry.
            let evt = hub.stream_state("evt.forge.pr").await?;
            self.entry_seen = Some((evt.created, evt.last));
            // What was said of the entry before is not of this one.
            self.status = (0, None);
            self.origins.status = None;
            self.missing = None;
            self.confirmed_rejection = None;
            self.unsigned = None;
        }
        self.state = Standing::Queued;
        self.entry = Some(request);
        let known = |l: &Self| {
            let denied = (l.denied_at, l.signoff_after);
            (denied, l.wrote.len(), l.status.1.clone())
        };
        let before = known(self);
        if let Some(a) = said.filter(|a| a.at().newer(&self.status_at())) {
            self.answered(a);
        }
        Ok(before != known(self))
    }

    fn denied(&mut self, ask: &Ask<'_>, trigger: At, reason: String) {
        let at = trigger.or_newer(ask.newest);
        self.state = Standing::Denied {
            seq: at.seq,
            origin: at.origin,
            main: ask.main.map(str::to_owned),
            reason,
        };
    }
}

/// The kit refuses a late try with this reason and keeps the reply for a day.
/// It still gives the lander a later try of the same id (#3036), so the reply
/// is no proof that the ask is dead.
const LATE: &str = "late: received after its until";

fn late(reply: &Reply) -> bool {
    reply.reason.as_deref() == Some(LATE)
}

/// The lander marks a refusal that says nothing of the change so.
fn again(reply: &Reply) -> bool {
    reply.value.as_ref().is_some_and(|v| v["again"] == true)
}

/// Every request rests on the rules and the row that were judged.
async fn unchanged(
    hub: &dyn Hub,
    reading: &Reading,
    task: &Task,
    rules: Revision,
    rev: Revision,
) -> Result<()> {
    routing::inputs::check(
        hub,
        reading,
        task,
        rules,
        None,
        &routing::inputs::Step::Landing,
    )
    .await?;
    ensure!(
        hub.doc_get(KEY).await?.is_some_and(|d| d.revision == rev),
        "landing inputs changed"
    );
    Ok(())
}

async fn put(hub: &dyn Hub, j: &mut Journal, land: &Land, rev: Revision) -> Result<Revision> {
    // Our own request belongs to this visit, however old its trigger is.
    let at = land.trigger_at().or_newer(land.visit_at());
    j.row.refusals.asked(&land.request, at);
    if !matches!(land.state, Standing::Refused(_)) {
        j.row.routing.group = None;
    }
    j.row.routing.land = Some(Box::new(land.clone()));
    j.save(hub, Some(rev)).await
}

/// What the lander's queue holds for this exact change.
pub(super) struct Entry {
    pub(super) request: String,
    /// The task it was asked for, as REPO#N, if that is not ours.
    task: Option<String>,
}

impl Entry {
    /// Whether it is ours and still in force. The queue's view can show one a
    /// while after its end.
    fn live(&self, said: &Refusals, now: &Visit, drops: &BTreeSet<String>) -> bool {
        self.task.is_none()
            && !drops.contains(&self.request)
            && said.ended(now, &self.request).is_none()
    }
}

/// The request of the entry that the lander's queue has in force for this
/// visit, whether or not a step stands in it. An answer to another entry says
/// nothing of the head: the entry in force finds each fault for itself.
pub(super) fn in_force(e: Option<&Entry>, row: &Row, now: &Visit) -> Option<String> {
    let drops = row.refusals.drops(now, row.task.issue);
    e.filter(|e| e.live(&row.refusals, now, &drops))
        .map(|e| e.request.clone())
}

/// Whether this queue of the lander can be gone by for the repository.
pub(super) fn readable(queue: &Doc, repo: &str) -> Result<()> {
    ensure!(
        crate::schema::accepts("doc.lander.queue.v1", &queue.value) && queue.value["repo"] == repo,
        "unreadable lander queue"
    );
    Ok(())
}

pub(super) async fn listed(
    hub: &dyn Hub,
    task: &Task,
    pr: u64,
    head: &str,
) -> Result<Option<Entry>> {
    let key = format!(
        "doc.lander.queue.{}",
        hgl_ai_kit::key_token(&task.repo).map_err(anyhow::Error::msg)?
    );
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    readable(&doc, &task.repo)?;
    let asks = doc.value["asks"].as_array().into_iter().flatten();
    let mut asks = asks.filter(|a| a["pr"] == pr && a["head"] == head);
    let Some(ask) = asks.next() else {
        return Ok(None);
    };
    ensure!(ask["repo"] == task.repo, "unreadable lander queue");
    // The lander leaves the task out where the PR is its own.
    let issue = ask["issue"].as_u64().unwrap_or(pr);
    Ok(ask["request"].as_str().map(|request| Entry {
        request: request.into(),
        task: (issue != task.issue).then(|| format!("{}#{issue}", task.repo)),
    }))
}
