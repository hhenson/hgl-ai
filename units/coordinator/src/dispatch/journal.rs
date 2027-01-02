use super::*;

impl Row {
    pub(crate) fn new(task: &Task) -> Self {
        Self {
            task: task.clone(),
            work: Work::default(),
            review: Default::default(),
            proofs: Default::default(),
            routing: Default::default(),
            refusals: Default::default(),
            closing: Default::default(),
            ended_asks: BTreeMap::new(),
            label_id: None,
            labels_in: None,
            pending: None,
            replaced_offers: BTreeSet::new(),
            replaced: Vec::new(),
            deferred: None,
            wants_room: false,
            awaits: None,
            short: None,
            parked: None,
            repo_full: false,
            resume: None,
            last_note: None,
            stepped: None,
            refused_binds: BTreeMap::new(),
            refused_offers: Vec::new(),
            rejected_bind: None,
            voided: None,
            one_more: Default::default(),
            unserved: Vec::new(),
            refused_ready: None,
            unassigned: None,
            reports: Vec::new(),
            reruns: Vec::new(),
            spent: None,
            unjudged: Vec::new(),
            failures: BTreeMap::new(),
            refused_commit: None,
            refused_builds: None,
            unbuilt: None,
            followed: false,
            waits: Default::default(),
            questions: Vec::new(),
            landed_answers: BTreeMap::new(),
            held: false,
            forge_conflicts: false,
            member_turn: false,
            saved: None,
        }
    }

    /// Find the EVT of each place that an earlier version saved without it,
    /// where a step compares it with one that came later.
    pub(super) fn date<'b>(&'b mut self, hub: &'b dyn Hub) -> BoxFuture<'b, Result<()>> {
        Box::pin(async move {
            let saved = self.saved;
            self.review.date(hub, &self.task).await?;
            self.labels_in = self.label_place(hub).await?.origin;
            for back in &mut self.unserved {
                back.date(hub, &self.review, saved).await?;
            }
            let own = self.routing.own_ask(hub, &self.review).await?;
            let born = |pr: Option<u64>| self.review.born(pr?);
            self.refusals.date(hub, own, born).await?;
            self.proofs
                .date(hub, &self.task, &self.review, saved)
                .await?;
            let (said, history, proofs) = (&self.refusals, &self.review, &self.proofs);
            self.closing
                .date(hub, &self.task, &self.review.issue_state)
                .await?;
            if let Some(refused) = &mut self.refused_ready {
                refused.date(hub, &self.review).await?;
            }
            if let Some(unbuilt) = &mut self.unbuilt {
                unbuilt.date(hub).await?;
            }
            for rerun in &mut self.reruns {
                rerun.date(hub).await?;
            }
            if let Some(refused) = &mut self.refused_builds {
                let known = (&self.reruns[..], self.unbuilt.as_deref());
                refused.date(hub, known, saved).await?;
            }
            for report in &mut self.reports {
                report.date(hub, saved).await?;
            }
            // A legacy sequence can predate this EVT even when its creation
            // time is lost. GONE adds no mark to a saved request's IDs.
            let mut retries = Vec::new();
            for last in self.failures.values_mut() {
                retries.push((last.at, &mut last.at_in));
            }
            if let Some(last) = &mut self.refused_commit {
                retries.push((last.at, &mut last.at_in));
            }
            if let Some(spent) = &mut self.spent {
                retries.push((spent.request.at, &mut spent.request.at_in));
                retries.push((spent.tried, &mut spent.tried_in));
            }
            for (seq, origin) in retries {
                if seq != 0 && origin.is_none() {
                    *origin = Origin::left(hub, seq, saved).await?;
                }
            }
            self.one_more.date(hub, saved).await?;
            let mut changes = None;
            for offer in &mut self.refused_offers {
                offer
                    .revision
                    .date(hub, saved, Some(&offer.binding), &mut changes)
                    .await?;
            }
            if let Some(step) = &mut self.pending {
                step.date(hub, saved, &mut changes).await?;
            }
            if let Some(wait) = &mut self.deferred {
                wait.date(hub, saved).await?;
            }
            for seq in std::mem::take(&mut self.replaced_offers) {
                self.replaced.push(At::of(seq, None));
            }
            for at in self.replaced.iter_mut().filter(|at| at.origin.is_none()) {
                at.origin = Origin::left(hub, at.seq, saved).await?;
            }
            let refused = self.unassigned.as_mut();
            if let Some(u) = refused.filter(|u| u.offered && u.at_in.is_none()) {
                u.at_in = Origin::left(hub, u.at, saved).await?;
            }
            self.routing.date_wait(hub, saved).await?;
            let routing = &mut self.routing;
            routing.date(hub, &self.task, said, history, proofs).await?;
            // An earlier version kept no list of them, but the origins of much else.
            if self.proofs.none_noted() {
                for evt in Origin::all_in(&serde_json::to_value(&*self)?) {
                    self.proofs.note(Some(evt));
                }
            }
            Ok(())
        })
    }

    /// The place of the label in force.
    pub(super) fn labelled(&self) -> At {
        At {
            seq: self.work.labels_at,
            origin: self.labels_in,
        }
    }

    /// The label at this place is in force now.
    pub(super) fn label(&mut self, at: At, id: String) {
        (self.work.labels_at, self.labels_in) = (at.seq, at.origin);
        self.label_id = Some(id);
    }

    /// The same, with the EVT also where an earlier version saved it without.
    pub(super) async fn label_place(&self, hub: &dyn Hub) -> Result<At> {
        let mut at = self.labelled();
        if at.seq > 0
            && at.origin.is_none()
            && let Some(id) = &self.label_id
        {
            let task = &self.task;
            let same = |m: &Message| matches!(fact(m), Ok(Fact::Labelled(t, _)) if t == *task);
            at.origin = Some(Origin::of_event(hub, at.seq, id, same).await?);
        }
        Ok(at)
    }

    /// State reads the same events and can be behind. That ends by itself, so
    /// it holds up no other task (#3559). An offer of room tries it too.
    pub(super) fn await_state(&mut self, through: u64) {
        self.awaits = Some(through);
        self.wants_room = true;
    }

    /// The open bind of the implementor. An operator's step has a list of its
    /// own.
    pub(super) fn open_step(&self) -> Option<&Step> {
        let step = self.pending.as_ref().filter(|_| !self.work.ended);
        step.filter(|p| p.asked.is_none() && p.choice.is_ok())
    }

    /// Whether a bind of the task has no known outcome: the implementor's, one
    /// of a review or a send-back, or one that its next lifetime waits for.
    pub(super) fn binds(&self) -> bool {
        self.open_step().is_some()
            || (!self.work.ended && self.routing.asked(&self.task).next().is_some())
            || self.reopens_after_bind()
    }

    /// Whether one of them is for this seat.
    pub(super) fn binds_seat(&self, seat: &hgl_ai_kit::Seat) -> bool {
        let mut asked = self.routing.asked(&self.task);
        !self.work.ended
            && (self.open_step().is_some_and(|p| p.worker.seat() == *seat)
                || asked.any(|(b, _)| b.worker.seat() == *seat))
    }

    /// The allowances whose reset tries this task again.
    pub(super) fn waits_for_usage(&self) -> Option<&Short> {
        let waits = self.wants_room && !self.work.ended;
        let own = self.short.as_ref().filter(|_| waits);
        own.or_else(|| self.stopped_for_usage())
    }

    /// Whether its last refusal found just these short.
    pub(super) fn short_of(&self, spent: &BTreeSet<allowance::Offered>) -> bool {
        match &self.short {
            Some(short) => short.spent == *spent,
            None => spent.is_empty(),
        }
    }

    /// The same for a turn that ran out. It waits for no place.
    pub(super) fn stopped_for_usage(&self) -> Option<&Short> {
        let author = self.spent.as_ref().and_then(|s| s.short.as_ref());
        author
            .or_else(|| self.routing.short())
            .filter(|_| !self.work.ended)
    }

    /// Whether a request that a spent or failed turn left is still due.
    pub(super) fn stopped(&self) -> bool {
        let binds = self.pending.as_ref().is_some_and(|p| p.resent.is_some());
        !self.work.ended && (binds || self.spent.is_some() || self.routing.quota.is_some())
    }

    /// Whether work of the task has begun, by a note or by a change.
    pub(super) fn begun(&self) -> bool {
        self.last_note.is_some() || self.review.step.is_some() || !self.work.writers.is_empty()
    }

    /// The questions to the owner that hold this task now (question.rs).
    pub(super) async fn asks_owner(
        &self,
        hub: &dyn Hub,
        reading: &Reading,
    ) -> Result<Vec<crate::question::Question>> {
        if self.work.ended {
            return Ok(Vec::new());
        }
        let open = reading.questions(hub).await?;
        self.asks_of(hub, reading, &open).await
    }

    /// Those of these open questions that hold this task.
    pub(super) async fn asks_of(
        &self,
        hub: &dyn Hub,
        reading: &Reading,
        open: &Questions,
    ) -> Result<Vec<crate::question::Question>> {
        if self.work.ended {
            return Ok(Vec::new());
        }
        let pulls: Vec<_> = self.review.numbers().collect();
        crate::question::of(hub, reading, open, &self.task, &pulls).await
    }

    /// The control seat that works the task itself: its topic wrote the change,
    /// and no implementor is bound or about to be. It stays that seat's while its
    /// pull request is closed and the issue is not.
    pub(super) fn control(&self, s: &Snapshot) -> Option<String> {
        if s.bindings(&self.task.worker("impl")).next().is_some() {
            return None;
        }
        // A push alone, with no pull request yet, does not claim the task.
        self.review.numbers().next()?;
        let now = self.review.visit();
        let head = now.as_ref().map(|v| v.head.as_str());
        self.review.writers.control(head)
    }

    /// The bridge's document of this worker and its binding in force. None if it has
    /// none, or while the document cannot be read.
    pub(super) async fn bound_now(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
    ) -> Result<Option<(Value, Binding)>> {
        if unread_worker(hub, worker).await?.is_some() {
            return Ok(None);
        }
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(None);
        };
        let mut seats = Snapshot::default();
        seats.seat(doc.clone())?;
        seats.set_aside(&self.task, &self.work.prior, self.reopened());
        let history = seats.workers.get(worker).filter(|h| !h.cleared);
        let binding = history.and_then(|h| h.current.clone());
        Ok(binding.map(|binding| (doc, binding)))
    }

    /// Whether an earlier lifetime of the task ended before this one.
    pub(super) fn reopened(&self) -> bool {
        self.life().is_some()
    }

    /// The EVT place of the opening that began this lifetime. None in the first.
    pub(super) fn life(&self) -> Option<u64> {
        Some(self.closing.started).filter(|at| *at > 0)
    }

    pub(super) fn eligible(&self, rules: &Rules, followed: bool) -> bool {
        self.wants_room && !followed && rules.starts(&self.task.repo, self.review.labels())
    }

    pub(super) fn key(task: &Task) -> String {
        format!("doc.coordinator.task.{}", task.key())
    }

    /// What an open land step for the current visit waits for, if any.
    pub(crate) fn open_land(&self) -> Option<String> {
        let visit = self.review.visit()?;
        let land = self.routing.land.as_deref()?;
        (land.open() && land.covers(&visit)).then(|| land.waiting())
    }

    /// EVT place that the task's timeline must fold through before routing.
    pub(crate) fn awaits_timeline(&self) -> Option<u64> {
        (self.review.step.is_some() && !self.work.ended)
            .then(|| self.review.writers.waiting_for())
            .flatten()
    }

    /// First sent, unanswered routing order and the seat that owes it.
    pub(crate) fn unanswered_order(&self) -> Option<(&'static str, String, Seat)> {
        self.routing_unanswered_order()
    }

    /// First sent escalation that has a recipient, and that seat.
    pub(crate) fn escalated(&self) -> Option<(String, Seat)> {
        self.routing_escalated()
    }

    /// Who wrote this head by the turns: a control seat's topic or a pin worker. In any
    /// other case it is the implementor's, as it is while one is bound.
    pub(crate) fn author(&self, head: &str) -> Seat {
        let author = self.review.writers.unassigned_author(head);
        author.unwrap_or_else(|_| self.task.worker("impl").seat())
    }

    pub(crate) async fn implementor_bound(&self, hub: &dyn Hub) -> Result<bool> {
        let bound = self.bound_now(hub, &self.task.worker("impl")).await?;
        Ok(bound.is_some())
    }

    /// First sent review/sendback park order waiting on room or allowance.
    pub(crate) fn parked_order(&self) -> Option<(&'static str, String)> {
        self.routing_parked()
    }

    /// Pull request number of a refused land step waiting for `main` to move, if any, and
    /// whether `step land` can renew it. It cannot while a member of its group stands.
    pub(crate) fn main_wait(&self) -> Option<(u64, bool)> {
        let visit = self.review.visit()?;
        let pr = self.routing.land_waits_for_main_move(&visit)?;
        Some((pr, self.routing.group_wait(Some(&visit)).is_none()))
    }

    /// The pull request and head of a land step that no event of the lander moves on.
    pub(crate) fn land_dead_end(&self) -> Option<(u64, String, DeadEnd)> {
        let visit = self.review.visit()?;
        let end = self.routing.land_dead_end(&visit)?;
        Some((visit.pr, visit.head, end))
    }

    /// A pull request that merged while the lander has no landing of it on record.
    pub(crate) fn unrecorded_merge(&self) -> Option<u64> {
        self.review.unrecorded().first().copied()
    }

    /// Whether the settings only followed its repository at its last route.
    pub(crate) fn followed(&self) -> bool {
        self.followed
    }

    /// Whether an escalation in force has no recipient.
    pub(crate) fn unheard_escalation(&self) -> bool {
        self.routing_unheard()
    }
}
