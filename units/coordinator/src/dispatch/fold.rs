use super::*;

/// The tasks that this event names, whatever it says of them.
pub(super) fn named(m: &Message) -> BTreeSet<Task> {
    let about = m.env.about.as_ref();
    let about = about.and_then(|a| Some((a.repo.clone()?, a.issue?)));
    // The forge names an issue by its number in the body.
    let number = m.body["number"].as_u64();
    let number = number.filter(|_| m.env.kind == "evt.forge.issue");
    let repo = m.env.about.as_ref().and_then(|a| a.repo.clone());
    let sent = m.env.seat_parts.as_ref().map(|p| p.seat.clone());
    let of = |field: &str| Seat::deserialize(&m.body[field]).ok();
    let seats = [sent, of("seat"), of("notify_parts")];
    let seats = seats.into_iter().flatten();
    let seats = seats.filter_map(|seat| match seat {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } => Some((repo, issue)),
        Seat::Control { .. } => None,
    });
    let all = about.into_iter().chain(repo.zip(number)).chain(seats);
    let all = all.filter(|(repo, issue)| is_repo(repo) && *issue > 0);
    all.map(|(repo, issue)| Task { repo, issue }).collect()
}

impl Handling<'_> {
    /// With `offer`, the step is for the room that this event made. Its refusal
    /// is then kept in the row, and `park` puts it on record.
    pub(super) async fn finish(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        mut revision: Revision,
        retry: bool,
        offer: Option<u64>,
    ) -> Result<(Handled, Revision)> {
        let step = journal.row.pending.as_ref().context("missing step")?;
        let replay = step.delivery();
        let scope = step.scope.clone();
        let mut admission = step.admission();
        // Scoped wakes can be offered again on redelivery, even when the
        // preceding refusal ("yet to clear", for example) had no park word.
        let record_admission = scope.is_some() || journal.row.parked.is_some();
        // Both labels and turn ends can arrive while the delivery is
        // skipped. Recheck the queue through the newest such trigger.
        let labels = journal.row.labelled();
        let labels = labels.newer(&step.at()).then_some(labels);
        let retry_at = [step.completed(), labels]
            .into_iter()
            .flatten()
            .reduce(At::or_newer)
            // The row keeps a repeated request, and no label makes it anew.
            .filter(|_| !step.in_place());
        let held_class = journal.row.work.class;
        let refused_before = journal.row.refused_offers.len();
        let mut outcome = Box::pin(self.resolve(hub, journal, &mut revision, retry)).await?;
        let refused_offer = journal.row.refused_offers.len() > refused_before;
        if matches!(outcome, Handled::Refused(_))
            && !refused_offer
            && let Some(trigger) = retry_at
        {
            // The void is proven. Replace the old reservation and consume
            // the trigger together, before asking for a fresh bind.
            if scope.is_some() && admission.is_some() {
                journal.row.replaced.push(replay);
            }
            Box::pin(self.admit(hub, journal, (trigger, false), held_class)).await?;
            outcome = if let Some(next) = &mut journal.row.pending {
                (next.replay, next.delivered_in) = (Some(replay.seq), replay.origin);
                // It is still for the room, if the first one was.
                if scope.is_some() {
                    next.mark = Step::new_mark(next.at(), true);
                }
                next.scope = scope;
                admission = next.admission();
                revision = journal.save(hub, Some(revision)).await?;
                Box::pin(self.resolve(hub, journal, &mut revision, false)).await?
            } else {
                Handled::Done
            };
        }
        // Save the decision with the removal of the pending step. State
        // also needs a direct refusal when it supersedes a queue park.
        let record_admission = record_admission || refused_offer;
        if let Handled::Refused(why) = &outcome
            && let Some(at) = offer.or(admission.filter(|_| record_admission))
        {
            journal.row.unassigned = Some(Unassigned {
                admission,
                at_in: self.place_of(hub, at).await?.origin,
                ..self.unassigned(at, why, offer.is_some())
            });
        }
        revision = journal.save(hub, Some(revision)).await?;
        self.state_wait(hub, journal, &mut revision).await?;
        Ok((outcome, revision))
    }

    /// [`Self::finish`], but a bind that gets no answer is left for later.
    /// Nothing is given then: the step stays open and keeps its place.
    pub(super) async fn try_finish(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        revision: Revision,
        retry: bool,
        offer: Option<u64>,
        trigger: u64,
    ) -> Result<Option<(Handled, Revision)>> {
        match Box::pin(self.finish(hub, journal, revision, retry, offer)).await {
            Ok((outcome, mut rev)) => {
                if offer.is_none() && matches!(outcome, Handled::Refused(_)) {
                    rev = self.park(hub, journal, rev).await?;
                }
                self.bind_over(hub, &journal.row.task).await?;
                Ok(Some((outcome, rev)))
            }
            Err(e) => {
                let task = &journal.row.task;
                self.bind_later(hub, task, trigger, e).await?;
                Ok(None)
            }
        }
    }

    /// Judge an event by its worker's document. While that cannot be read, keep
    /// the event and those after it. The caller saves the row.
    pub(super) async fn judge_or_keep(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
    ) -> Result<()> {
        if row.unjudged.contains(&m.env.id) {
            return Ok(());
        }
        if row.unjudged.is_empty() && unread_by(hub, m).await?.is_none() {
            return Box::pin(self.judge(hub, row, m)).await;
        }
        row.unjudged.push(m.env.id.clone());
        Ok(())
    }

    pub(super) async fn judge(&self, hub: &dyn Hub, row: &mut Row, m: &Message) -> Result<()> {
        if m.env.kind == "evt.bridge.seat" {
            let w = Worker::deserialize(&m.body["seat"])?;
            let mut observed = Snapshot::default();
            if let Some(d) = hub.doc_get(&closing::doc_key(&w.seat())?).await? {
                observed.seat(d.value)?;
            }
            let at = At::read(hub, m).await?;
            row.proofs.seat(m, at, &w, observed.workers.get(&w));
            return Ok(());
        }
        if m.env.kind == "evt.builder.not_run" {
            if let Fact::NotRun(work) = fact(m)? {
                let at = At::read(hub, m).await?;
                Box::pin(self.not_run(hub, row, at, *work)).await?;
            }
            return Ok(());
        }
        self.halted(hub, row, m).await?;
        if m.env.kind == "evt.bridge.turn" {
            Box::pin(self.ran_out(hub, row, m)).await?;
        }
        Ok(())
    }

    /// Judge the events that were kept, in order, once the document can be read.
    pub(super) async fn judge_kept(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        while let Some(id) = j.row.unjudged.first().cloned() {
            // EVT can have dropped it by now.
            if let Some(m) = hub.fetch(&id).await? {
                if let Some(unread) = unread_by(hub, &m).await? {
                    return Err(unread.into());
                }
                Box::pin(self.judge(hub, &mut j.row, &m)).await?;
            }
            j.row.unjudged.remove(0);
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// What this delivery says, with the message that says it: the first copy
    /// of its event, or each conflict between the two.
    pub(super) async fn read(
        &self,
        hub: &dyn Hub,
        m: &Message,
    ) -> Result<Vec<(Message, Fact)>, Handled> {
        // A duplicate can arrive while the original delivery is set aside.
        // Resolve its first EVT place before ordering, dedup or publication.
        let original = match hub.fetch(&m.env.id).await {
            Ok(value) => value,
            Err(e) => return Err(Handled::Stuck(e.to_string())),
        };
        let inconsistent = || Err(Handled::Refused("inconsistent event identity".into()));
        let writes =
            |e: &Message| e.body["can_write"] == true || e.body["phase"] == "round-end-done";
        let m = match &original {
            Some(first)
                if first.place.seq <= m.place.seq
                    && crate::writers::authenticated(first)
                    && crate::writers::authenticated(m)
                    && (writes(first) || writes(m)) =>
            {
                // The retained ID can resolve before either delivery was
                // folded. A conflicting copy must invalidate the writer
                // even if the original has already been acknowledged. Mark
                // the task each copy claims writer evidence for, which may
                // differ from the task the other copy names.
                if first.body != m.body || crate::writers::fixed(first) != crate::writers::fixed(m)
                {
                    let mut tasks = Vec::new();
                    for copy in [first, m] {
                        if writes(copy)
                            && let Ok(Fact::Turn(task)) = fact(copy)
                            && !tasks.contains(&task)
                        {
                            tasks.push(task);
                        }
                    }
                    if tasks.is_empty() {
                        return inconsistent();
                    }
                    let conflict = |task| (m.clone(), Fact::WriterConflict(task));
                    return Ok(tasks.into_iter().map(conflict).collect());
                }
                first
            }
            // Two authenticated answers for one target under one EVT ID
            // contradict each other, in either delivery order. A copy with
            // the same fixed envelope and body is the original published
            // again, like an exact copy, and keeps the first place.
            Some(first)
                if first.place.seq <= m.place.seq
                    && (first.env != m.env || first.body != m.body)
                    && let (Ok(Fact::Receipt(task, one)), Ok(Fact::Receipt(again, other))) =
                        (fact(first), fact(m))
                    && task == again =>
            {
                if first.env.fixed() == m.env.fixed() && first.body == m.body {
                    first
                } else {
                    let signoff = [first, m]
                        .iter()
                        .any(|copy| copy.env.kind == "evt.roles.signoff");
                    let targets = vec![one.target(), other.target()];
                    let conflict = Fact::ReceiptConflict(task, signoff, targets);
                    return Ok(vec![(m.clone(), conflict)]);
                }
            }
            Some(first)
                if first.env != m.env
                    || first.body != m.body
                    || first.place.stream != m.place.stream
                    || first.place.seq > m.place.seq =>
            {
                return inconsistent();
            }
            Some(first) => first,
            None => m,
        };
        let mut fact = match fact(m) {
            Ok(Fact::Pull(mut o)) => {
                o.indexed = original.is_some();
                Fact::Pull(o)
            }
            Ok(f) => f,
            Err(e) => return Err(Handled::Refused(e.to_string())),
        };
        // Their order is told across a remade EVT.
        let origin = match &mut fact {
            Fact::Lander(a) => Some(&mut a.origin),
            Fact::Refusal(r) => Some(&mut r.origin),
            Fact::Receipt(_, seen) => Some(&mut seen.origin),
            Fact::Withheld(_, said) => Some(&mut said.origin),
            Fact::Pull(o) => Some(&mut o.origin),
            Fact::Said(_, said) => Some(&mut said.origin),
            Fact::Tested(_, run) => Some(&mut run.origin),
            _ => None,
        };
        if let Some(origin) = origin {
            let read = crate::evt::Origin::read(hub, m).await;
            *origin = Some(read.map_err(|e| Handled::Stuck(e.to_string()))?);
        }
        Ok(vec![(m.clone(), fact)])
    }

    /// The fact with its task, as far as one is proved, and what its PR
    /// brings to the task.
    pub(super) async fn locate(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
    ) -> Result<Result<Found, &'static str>> {
        // Keep the row summaries bounded. Architect feedback has its own masked archive.
        let fact = match fact {
            Fact::Refusal(r) => Fact::Refusal(r.bound(self.tuning.get().lander_text_bytes)),
            Fact::Withheld(task, mut said) => {
                said.retain(hub, m).await?;
                let kept = said.bound(self.tuning.get().round_evidence_bytes);
                Fact::Withheld(task, Box::new(kept))
            }
            fact => fact,
        };
        // The lander answers for a PR. Its task was proved first, or the
        // answer is kept until it is.
        let answered = match &fact {
            Fact::Lander(a) => {
                let keep = |r: &mut crate::refusal::Refusals| {
                    let status = matches!(a.what, crate::lander::What::Status(..));
                    let request = a.request.as_ref().filter(|_| status);
                    let asked = request.is_some_and(|id| r.asked(id, a.at()));
                    // What it says of the review counts once a step stands.
                    r.hear(a, None) | asked | r.dropped(a, None)
                };
                Some((
                    crate::pull::Observation::answered(hub, (&a.repo, a.pr), keep).await?,
                    a.issue,
                ))
            }
            Fact::Refusal(r) => {
                let keep = |kept: &mut crate::refusal::Refusals| {
                    kept.record(&m.env.id, r.clone(), None);
                    true
                };
                Some((
                    crate::pull::Observation::answered(hub, (&r.repo, r.pr), keep).await?,
                    r.issue,
                ))
            }
            Fact::Withheld(None, said) => {
                let target = said.target().context("missing PR")?;
                let id = &m.env.id;
                Some((
                    crate::pull::Observation::withheld(hub, target, id, said).await?,
                    None,
                ))
            }
            _ => None,
        };
        let task = match answered {
            Some((Some(task), Some(n))) if task.issue != n => {
                return Ok(Err("conflicting PR owner"));
            }
            Some((owner, _)) => owner,
            None => fact.task().cloned(),
        };
        let mut staged = None;
        let (fact, task) = match fact {
            Fact::Landed(l) => match Self::landed_task(hub, At::read(hub, m).await?, &l).await? {
                Ok(Some(task)) => (Fact::Closed(task.clone(), Some(l)), Some(task)),
                Ok(None) => (Fact::Other, None),
                Err(why) => return Ok(Err(why)),
            },
            Fact::Pull(o) => match o.stage(hub).await? {
                Ok(Some((task, with))) => {
                    staged = Some(with);
                    (Fact::Pull(o), Some(task))
                }
                Ok(None) => (Fact::Pull(o), None),
                Err(why) => return Ok(Err(why)),
            },
            fact => (fact, task),
        };
        Ok(Ok(Found { fact, task, staged }))
    }

    /// [`Self::handle_fact`] on the heap, as `boxed_routed` in `routing.rs`.
    pub(super) fn boxed_handle_fact<'b>(
        &'b self,
        hub: &'b dyn Hub,
        m: &'b Message,
        fact: Fact,
    ) -> BoxFuture<'b, Result<Handled>> {
        Box::pin(self.handle_fact(hub, m, fact))
    }

    /// Keep in the row of each task that this event names, if there is one, that it
    /// had an event in the EVT that was there as it came. An event that is folded has
    /// done so.
    pub(super) async fn note_unfolded(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let Some(evt) = self.evt.filter(|_| !self.folded.load(Ordering::Relaxed)) else {
            return Ok(());
        };
        for task in named(m) {
            if self.kept.noted(&task, &evt) {
                continue;
            }
            let row = match beside::<Journal>(hub, KEY).await? {
                Some(journal) if journal.row.task == task => Some(journal.row),
                _ => {
                    let archive = beside::<Archive>(hub, &Row::key(&task)).await?;
                    archive.map(|archive| archive.row)
                }
            };
            if row.is_some_and(|row| !row.work.ended && !row.proofs.noted(&evt)) {
                let reads = self.tuning.get().history_reads;
                let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
                if j.row.proofs.note(Some(evt)) {
                    j.save(hub, rev).await?;
                }
            }
            self.kept.note(task, evt);
        }
        Ok(())
    }

    pub(super) async fn handle_fact(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
    ) -> Result<Handled> {
        // Before anything picks an account by a reading from before this turn.
        if m.env.kind == "evt.bridge.turn" {
            boxed(|| allowance::ran_out(hub, &m.body)).await?;
            boxed(|| self.seat_failures(hub, m)).await?;
        }
        if main_results::of_main(m) {
            boxed(|| self.main_result(hub, m)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::Rules(changed) = &fact
            && touch::affects_seat(changed)
        {
            boxed(|| self.main_failures(hub)).await?;
        }
        let mut touched = touch::touched(m, &fact);
        if m.env.kind == "evt.coordinator.decision"
            && m.env.sender == hub.identity()
            && m.body["state"] == "not-acted"
            && ((m.body["rule"] == expected::RECHECK && m.body["action"] == "again")
                || (m.body["rule"] == "queue-bind-refused" && m.body["action"] == "park"))
        {
            // The regular round looks at each open review once, whatever ended since.
            if m.body["rule"] == expected::RECHECK {
                let look = Look::all().touched(touched);
                boxed(|| self.route_reviews(hub, m.place.seq, look, None, None)).await?;
                self.reviews_looked().await;
            }
            boxed(|| self.offer_room(hub, m.place.seq, true, Some(m))).await?;
            return Ok(Handled::Done);
        }
        if let Fact::Limited(worker) = &fact {
            boxed(|| self.move_worker(hub, worker, m.place.seq)).await?;
            return Ok(Handled::Done);
        }
        if m.env.kind == "evt.scheduler.tick" {
            boxed(|| expected::observe(hub, m)).await?;
            boxed(|| self.remind_controller(hub)).await?;
            // Whatever a wait has missed is found here.
            boxed(|| self.wake_waiting(hub, None, m.place.seq)).await?;
        }
        let run_triage = match &fact {
            Fact::Rules(changed) => touch::affects_triage(changed),
            _ => true,
        };
        if run_triage {
            boxed(|| self.triage(hub, m)).await?;
        }
        boxed(|| self.refill(hub, m)).await?;
        if let Fact::StepAgain(task) = &fact {
            boxed(|| self.step_again(hub, task, m.place.seq)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::BindAgain(task) = &fact {
            // Another bind can have found the host silent since this wake. The
            // task then has a later one.
            if !again::held(&BIND, hub).await?.contains(task) {
                boxed(|| self.bind_again(hub, task, m.place.seq, touched)).await?;
            }
            return Ok(Handled::Done);
        }
        if let Fact::Answered(task) = &fact {
            // Work in hand goes on, and a task that has yet to start takes its
            // turn among those that wait.
            boxed(|| self.route(hub, task, m.place.seq)).await?;
            boxed(|| self.fill_room(hub, m.place.seq, true)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::Asked(task) = &fact {
            // The hold goes on record. If the task gives up its place, `handle`
            // offers the room.
            boxed(|| self.route(hub, task, m.place.seq)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::HelperAsked(ask) = &fact {
            boxed(|| self.helper_asked(hub, m.place.seq, ask)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::Rules(changed) = &fact {
            let mut keys = touch::rule_keys(changed);
            if keys.is_empty() {
                return Ok(Handled::Done);
            }
            let owed = self.has_owed().await;
            if owed {
                keys.extend(self.owed().await.keys().iter().cloned());
            }
            let selected =
                boxed(|| self.route_waiters(hub, m.place.seq, &keys, None, None)).await?;
            if owed || self.room_needed(hub, &selected).await? {
                boxed(|| self.offer_room(hub, m.place.seq, true, Some(m))).await?;
            }
            if owed {
                self.looked().await;
            }
            return Ok(Handled::Done);
        }
        // A review that waits for the login alone is not listed, so the sign-in
        // itself offers the room. What usage still holds back is listed then.
        let back = match &fact {
            Fact::Reading(reading) => {
                if !allowance::heard(hub, reading, At::read(hub, m).await?).await? {
                    return Ok(Handled::Done);
                }
                true
            }
            fact => matches!(fact, Fact::Allowance),
        };
        if back {
            // A review of work in hand goes before a new task.
            let look = Look::all().and(self.owed().await).touched(touched);
            boxed(|| self.route_reviews(hub, m.place.seq, look, None, None)).await?;
            boxed(|| self.fill_room(hub, m.place.seq, true)).await?;
            self.looked().await;
            return Ok(Handled::Done);
        }
        let landed = m.env.kind == "evt.lander.landed";
        let names_main = landed
            || match &fact {
                Fact::Lander(a) => matches!(a.what, crate::lander::What::Status { .. }),
                Fact::Refusal(r) => r.main.is_some(),
                _ => false,
            };
        let mut main = if names_main {
            let Some(write) = boxed(|| routing::MainWrite::prepare(hub, m, &fact)).await? else {
                return Ok(Handled::Refused("contradictory train landing".into()));
            };
            Some(write)
        } else {
            None
        };
        let Found { fact, task, staged } = match boxed(|| self.locate(hub, m, fact)).await? {
            Ok(found) => found,
            Err(why) => return Ok(Handled::Refused(why.into())),
        };
        touch::located(&mut touched, m, &fact, task.as_ref());
        if !names_main {
            boxed(|| self.release_group(hub, m, &fact)).await?;
        }
        if names_main {
            let status = status::Status::of(&fact);
            if let Some(write) = &mut main {
                write.save(hub).await?;
                boxed(|| self.release_group(hub, m, &fact)).await?;
            }
            let mut began = false;
            let mut current = None;
            let mut result = Handled::Done;
            // Release the landed task's reservations first so waiting
            // candidates see the newly available account on this event.
            if let Some(task) = &task {
                result = boxed(|| self.fold(hub, m, fact, task.clone(), None)).await?;
                // One that is refused can have finished the reading as well.
                let row = Row::newest(hub, task).await?;
                began = row.closing.replayed == m.place.seq;
                if !began && !matches!(result, Handled::Done) {
                    return Ok(result);
                }
                current = Some(row);
            }
            if !began
                && let (Some(status), Some(write)) = (status, &main)
                && !boxed(|| self.status_reviews(hub, status, current.as_deref(), write)).await?
            {
                return Ok(result);
            }
            drop(current);
            let follows = main.as_ref().is_some_and(|write| write.follows);
            let moved = main.as_ref().is_some_and(|write| write.reviews_due());
            let repo = if let Some(write) = &mut main {
                Some(write.finish(hub).await?)
            } else {
                None
            };
            // Only an accepted train can offer its resulting main. MainWrite
            // has checked the entire remaining suffix and saved the tip.
            if landed
                && let Some(repo) = repo
                && !self.landing.followed(repo)
                && self.tuning.follow().get(repo).is_some_and(|f| f.enabled)
                && routing::newest_main(hub, repo)
                    .await?
                    .is_some_and(|(_, tip)| m.body["merge"]["resulting_main"] == tip)
            {
                follow::record(hub, repo, m).await?;
            }
            if let Some(task) = &task
                && (landed || began)
            {
                boxed(|| self.route(hub, task, m.place.seq)).await?;
            }
            // One that landed or began was routed above.
            let own = task.as_ref().filter(|_| !landed && !began);
            let closing = task.as_ref().filter(|_| landed);
            if landed && !began {
                // A change can have waited for this member alone.
                if follows
                    && let Some(about) = &m.env.about
                    && let (Some(repo), Some(pr)) = (&about.repo, about.pr)
                {
                    boxed(|| self.route_released(hub, repo, pr, m.place.seq)).await?;
                }
                // So can the work of another task, which its worker said.
                if let Some(task) = &task {
                    boxed(|| self.wake_waiting(hub, Some(task), m.place.seq)).await?;
                }
                // Main moved for the tasks of the repository that wait for it. The
                // first member of a train says so for the whole group.
                let mut look = Look::waiting();
                if let Some(repo) = repo {
                    if follows {
                        touched.remove(&touch::Key::Main(repo.to_owned()));
                    } else {
                        look = look.moved_main(repo);
                    }
                }
                self.owe(m.place.seq, look.touched(touched)).await;
                return Ok(result);
            }
            // The lander refuses each change of a group. Only a main that is new says
            // anything of the other changes.
            if m.env.kind == "evt.lander.refused" && !moved && !began {
                let row = match own {
                    Some(task) => Some(Row::newest(hub, task).await?),
                    None => None,
                };
                if let Some(row) = row.filter(|r| !r.work.ended)
                    && (row.review.step.is_some() || row.has_pin_correction())
                {
                    boxed(|| self.route(hub, &row.task, m.place.seq)).await?;
                }
                return Ok(result);
            }
            if closing.is_some() {
                let look = Look::all().touched(touched);
                boxed(|| self.route_reviews(hub, m.place.seq, look, closing, own)).await?;
            } else if began {
                touched.insert(touch::Key::Hand);
                let mut look = Look::waiting();
                if let Some(repo) = repo {
                    if moved {
                        look = look.moved_main(repo);
                    } else {
                        touched.remove(&touch::Key::Main(repo.to_owned()));
                    }
                }
                let past = task.as_ref();
                boxed(|| self.route_reviews(hub, m.place.seq, look.touched(touched), past, None))
                    .await?;
            } else {
                let mut keys = BTreeSet::new();
                if let Some(repo) = repo {
                    keys.insert(touch::Key::Main(repo.to_owned()));
                }
                if let Some(own) = own {
                    keys.insert(touch::Key::Fold(own.clone()));
                }
                boxed(|| self.route_waiters(hub, m.place.seq, &keys, None, own)).await?;
            }
            if let Some(write) = main {
                write.reviewed(hub).await?;
            }
            // Work in hand goes on before a new task starts.
            if let Some(task) = task.as_ref().filter(|_| landed) {
                boxed(|| self.wake_waiting(hub, Some(task), m.place.seq)).await?;
            }
            // An end makes room.
            if began {
                boxed(|| self.offer_room(hub, m.place.seq, false, None)).await?;
            }
            return Ok(result);
        }
        let Some(task) = task else {
            return Ok(Handled::Done);
        };
        if matches!(&fact, Fact::WaitAgain(_)) && again::RetryLists::read(hub).await?.lists(&task) {
            return Ok(Handled::Done);
        }
        let seat = match &fact {
            Fact::Bound(_, seat) => Some(seat.clone()),
            _ => None,
        };
        let bound = seat.is_some();
        let opened = matches!(fact, Fact::Reopened(_));
        let answered = matches!(fact, Fact::Done(..));
        let receipt = matches!(fact, Fact::Receipt(..));
        let tested = matches!(fact, Fact::Tested(..));
        let result = boxed(|| self.fold(hub, m, fact, task.clone(), staged)).await?;
        // Any event of the task can finish the reading of a new lifetime.
        let (ended, began) = boxed(|| self.ended_or_began(hub, &task, m.place.seq)).await?;
        // It is only kept: the Ready that follows is what moves the task.
        if tested && !ended && !began {
            return Ok(result);
        }
        // The bridge wrote a bind that had no answer.
        if let Some(seat) = &seat
            && !began
            && again::lists(&BIND, hub, &task).await?
            && Row::newest(hub, &task).await?.binds_seat(seat)
        {
            boxed(|| self.bind_again(hub, &task, m.place.seq, touched)).await?;
            return Ok(result);
        }
        if !began && (bound || !matches!(result, Handled::Done)) {
            // A refused bind ends the wait for the document all the same.
            if !bound && matches!(result, Handled::Refused(_)) {
                let reads = self.tuning.get().history_reads;
                let (j, _) = Journal::load(hub, &self.reading, &task, None, reads).await?;
                crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
            }
            return Ok(result);
        }
        boxed(|| self.route(hub, &task, m.place.seq)).await?;
        if ended || opened {
            boxed(|| self.wake_waiting(hub, Some(&task), m.place.seq)).await?;
        }
        if ended && !(began || answered || opened) {
            self.owe(m.place.seq, Look::waiting().touched(touched))
                .await;
            return Ok(result);
        }
        // An end without a landing frees the same accounts as one with it. The
        // row of a new lifetime no longer has the end of the one before. A
        // helper's finished ask frees its place on an account.
        if ended || began || answered {
            if began {
                touched.insert(touch::Key::Hand);
            }
            let look = Look::waiting().touched(touched);
            boxed(|| self.route_reviews(hub, m.place.seq, look, None, None)).await?;
        }
        // The review of a landed change held back the task's own author.
        let freed = receipt && {
            let row = Row::newest(hub, &task).await?;
            row.wants_room && !row.work.ended && row.routing.landed.is_none()
        };
        // A label of the new lifetime can have come before it began.
        if ended || opened || began || answered || freed {
            boxed(|| self.fill_room(hub, m.place.seq, false)).await?;
        }
        Ok(result)
    }

    /// Whether the task ended at this event, and whether this delivery read
    /// its new lifetime through. The row says so again to a redelivery.
    pub(super) async fn ended_or_began(
        &self,
        hub: &dyn Hub,
        task: &Task,
        at: u64,
    ) -> Result<(bool, bool)> {
        let closing = Row::newest(hub, task).await?.closing;
        Ok((closing.ended_at(at), closing.replayed == at))
    }

    // The lander names the task where it knows it. A merge by the owner's
    // hand names its PR alone, whose proved binding then gives the task.
    pub(super) async fn landed_task(
        hub: &dyn Hub,
        at: At,
        l: &crate::events::Landing,
    ) -> Result<Result<Option<Task>, &'static str>> {
        let proved = match l.pr {
            Some(pr) => crate::pull::Observation::landed(hub, (&l.repo, pr), at, l).await?,
            None => None,
        };
        if let (Some(named), Some(proved)) = (l.issue, &proved)
            && named != proved.issue
        {
            return Ok(Err("landing names another task than its PR"));
        }
        Ok(Ok(proved.or(l.issue.map(|issue| Task {
            repo: l.repo.clone(),
            issue,
        }))))
    }

    pub(super) async fn fold(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
        task: Task,
        initial: Option<crate::pull::Staged>,
    ) -> Result<Handled> {
        let folded = self.boxed_fold_one(hub, m, fact, task.clone(), initial, false);
        match folded.await {
            // A reopened issue waits for the bind of its earlier lifetime.
            Err(e) => {
                self.bind_later(hub, &task, m.place.seq, e).await?;
                Ok(Handled::Done)
            }
            done => done,
        }
    }

    /// [`Self::fold_one`] on the heap. A replay holds one inside another.
    pub(super) fn boxed_fold_one<'b>(
        &'b self,
        hub: &'b dyn Hub,
        m: &'b Message,
        fact: Fact,
        task: Task,
        initial: Option<crate::pull::Staged>,
        replay: bool,
    ) -> BoxFuture<'b, Result<Handled>> {
        Box::pin(self.fold_one(hub, m, fact, task, initial, replay))
    }

    /// With `replay`, of a lifetime that began before this event, only change
    /// the row: what was issued for it in the one before is not issued again.
    pub(super) async fn fold_one(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
        task: Task,
        initial: Option<crate::pull::Staged>,
        replay: bool,
    ) -> Result<Handled> {
        self.folded.store(true, Ordering::Relaxed);
        let tuning = self.tuning.get();
        let trigger = m.place.seq;
        let load = async || {
            Journal::load(
                hub,
                &self.reading,
                &task,
                Some(trigger),
                tuning.history_reads,
            )
            .await
        };
        let (mut journal, mut revision) = load().await?;
        // A cut after a direct refusal can leave only its publication owed.
        if let Some(rev) = revision
            && journal.row.unassigned.as_ref().is_some_and(|u| !u.told)
        {
            revision = Some(self.park(hub, &mut journal, rev).await?);
        }
        if !replay && journal.row.closing.replay.is_some() {
            self.replay(hub, &task, trigger).await?;
            (journal, revision) = load().await?;
        }
        // A skipped delivery may still owe its publication. A later step
        // must never supersede an ID that the hub hasn't recorded.
        boxed(|| self.publish_owed(hub, &mut journal, &mut revision)).await?;
        // A skipped bind, or one with no answer, still reserves room. Only
        // its own redelivery or `bind_again` retries it, so unrelated tasks
        // and completions can proceed.
        // Another event can have its place in an EVT that was made again.
        let own = match journal.row.pending.as_ref().map(Step::delivery) {
            Some(delivery) if delivery.seq == trigger => delivery.is(&At::read(hub, m).await?),
            _ => false,
        };
        if own {
            // Fence a concurrent first refusal before another request can
            // be in flight. On replay the previous outcome is unknown.
            let revision = journal.save(hub, revision).await?;
            // A task can be offered the room of its own event. A wake's step
            // has a scope too, and is an offer only if a lifetime began there.
            let scoped = journal
                .row
                .pending
                .as_ref()
                .is_some_and(|p| p.scope.is_some());
            let woken = matches!(fact, Fact::Wake(_) | Fact::WaitAgain(_) | Fact::Cleared(_))
                && journal.row.closing.replayed != trigger;
            // The bind of a repeated request is not the event's own either.
            let resent = journal.row.pending.as_ref();
            let resent = resent.is_some_and(|p| p.resent.is_some());
            let offer = (resent || scoped && !woken).then_some(trigger);
            let done = self.try_finish(hub, &mut journal, revision, true, offer, trigger);
            let Some((outcome, revision)) = done.await? else {
                return Ok(Handled::Done);
            };
            if offer.is_some() {
                // The bind was refused, and not the event: the rest follows.
                self.park(hub, &mut journal, revision).await?;
                return Ok(Handled::Done);
            }
            return Ok(outcome);
        }
        if journal.row.work.ended {
            // Every event of an ended task takes up what its end still owes.
            let Some(mut rev) = revision else {
                return Ok(Handled::Done);
            };
            let at = At::read(hub, m).await?;
            let issue = &mut journal.row.review.issue_state;
            let newer = match fact {
                Fact::Closed(_, None) => issue.close(at, &m.body["closed_at"]),
                Fact::Reopened(_) => issue.open(at),
                _ => false,
            };
            let wait_again = matches!(fact, Fact::WaitAgain(_));
            match fact {
                Fact::Bound(_, seat) => self.late(hub, &mut journal, &mut rev, seat).await?,
                Fact::Seat(w) => self.late(hub, &mut journal, &mut rev, w.seat()).await?,
                Fact::Reopened(_) if journal.row.reopens() => {
                    self.reopen(hub, &mut journal, &mut rev, trigger).await?;
                    return Ok(Handled::Done);
                }
                Fact::Closed(_, Some(l))
                    if journal.row.corrects(&l) && journal.row.of_before(at, &l) =>
                {
                    journal.row.review.hold_former(at, l);
                    rev = journal.save(hub, Some(rev)).await?;
                }
                Fact::Closed(_, Some(l)) if journal.row.corrects(&l) => {
                    match journal.row.lands(hub, &l).await? {
                        Lands::Refused(why) => return Ok(Handled::Refused(why.into())),
                        Lands::Early => journal.row.review.hold(at, l),
                        Lands::Ends => journal.correct(hub, (at, at), l).await?,
                    }
                    rev = journal.save(hub, Some(rev)).await?;
                }
                Fact::Pull(o)
                    if journal.row.closing.unlanded() && journal.row.review.after_end(&o) =>
                {
                    journal.take_landings(hub, at).await?;
                    rev = journal.save(hub, Some(rev)).await?;
                }
                _ if newer => rev = journal.save(hub, Some(rev)).await?,
                _ => (),
            }
            if journal.row.reopens() {
                self.reopen(hub, &mut journal, &mut rev, trigger).await?;
            } else {
                self.close_out(hub, &mut journal, &mut rev).await?;
                if wait_again {
                    crate::waiting::sync(hub, &self.reading, &journal.row).await?;
                }
            }
            return Ok(Handled::Done);
        }
        // Keep the limits from before the load, even if a health check
        // refreshed them while we waited. The revision follows the last load.
        let live = (journal, revision, &tuning);
        Box::pin(self.fold_live(hub, m, fact, initial, replay, live)).await
    }

    /// `fold_one` of a task that has not ended. It has its own future, so that
    /// a reopened issue, whose events are folded inside that of its opening,
    /// does not hold this frame twice on one stack.
    pub(super) async fn fold_live(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
        initial: Option<crate::pull::Staged>,
        replay: bool,
        (mut journal, mut revision, tuning): (Journal, Option<Revision>, &crate::Tuning),
    ) -> Result<Handled> {
        let task = journal.row.task.clone();
        let trigger = m.place.seq;
        let at = At::read(hub, m).await?;
        // On record at once, also if nothing else of this event is kept.
        let mut new = journal.row.proofs.note(self.evt);
        new |= journal.row.proofs.note(at.origin);
        if new && journal.row.saved.is_some() {
            revision = Some(journal.save(hub, revision).await?);
        }
        if let Fact::Bound(_, seat) = &fact {
            // The bridge wrote the bind of a step that had no answer.
            if let Some(rev) = revision
                && journal.row.binds_for_operator(seat)
            {
                let (_, rev) = self.resume(hub, &mut journal, rev, Some(trigger)).await?;
                self.park(hub, &mut journal, rev).await?;
            }
            return Ok(Handled::Done);
        }
        if journal.row.closing.stale(at, &fact) {
            return Ok(Handled::Done);
        }
        let row = &mut *journal.row;
        let previous_class = row.work.class;
        let before_parked = row.parked;
        let wait_again = matches!(fact, Fact::WaitAgain(_));
        let shared = matches!(fact, Fact::WriterConflict(_));
        // Replays finish publication above. Never mint a second outcome
        // under an old trigger if the rules have changed in the meantime.
        let mut changed = false;
        let mut woken = false;
        let mut attempt = match fact {
            Fact::Seat(_) => {
                self.judge_or_keep(hub, row, m).await?;
                false
            }
            Fact::Refusal(refusal) => {
                if let Some(land) = &mut row.routing.land {
                    land.refused(&refusal);
                }
                let now = row.review.visit();
                row.refusals.record(&m.env.id, refusal, now.as_ref());
                false
            }
            Fact::Unserved(_, refusal) => {
                let why = self.unserved(hub, &mut journal, at, &refusal).await?;
                if let Some(why) = why {
                    return Ok(Handled::Refused(why.into()));
                }
                false
            }
            Fact::Receipt(_, proof) => {
                row.proofs
                    .record(&m.env.id, *proof, tuning.round_evidence_bytes);
                false
            }
            Fact::Withheld(_, said) => {
                row.proofs.withhold(&m.env.id, *said);
                false
            }
            Fact::Ready(_) => {
                match row.review.ready(m, at) {
                    Err(why) => {
                        journal.save(hub, revision).await?;
                        return Ok(Handled::Refused(why.into()));
                    }
                    Ok(false) => return Ok(Handled::Done),
                    Ok(true) => changed = true,
                };
                row.reports.retain(|r| !r.resolved_by_ready(at));
                if let Some(order) = self.told_before(hub, row, m, at).await? {
                    row.routing.repeat(at, order);
                }
                false
            }
            Fact::Pull(o) => {
                let mut staged = initial.context("missing staged PR")?;
                let pull = if row.closing.retires(Some(o.number)) {
                    let began = row.closing.began();
                    let Some(pull) = row.review.returns(hub, &o, began).await? else {
                        journal.save(hub, revision).await?;
                        return Ok(Handled::Done);
                    };
                    row.closing.retired.remove(&o.number);
                    pull
                } else if row.review.knows(o.number) {
                    staged.pull
                } else {
                    staged.date(hub, &task.repo).await?;
                    row.absorb(staged)
                };
                match row.review.observe(hub, &o, pull).await? {
                    Err(why) => {
                        // It can state the head of a landing all the same.
                        let landed = journal.take_landings(hub, at).await?;
                        if landed != Some(closing::Taken::Settled) {
                            journal.save(hub, revision).await?;
                            return Ok(Handled::Refused(why.into()));
                        }
                        changed = true;
                    }
                    Ok(false) => return Ok(Handled::Done),
                    Ok(true) => changed = true,
                };
                let row = &mut *journal.row;
                if !row.work.ended && row.review.over() {
                    row.reconcile_pulls(hub).await?;
                }
                if !row.work.ended && row.review.over() {
                    journal.end(hub, (at, at), None).await?;
                }
                false
            }
            Fact::WriterConflict(_) => {
                changed = row.review.writers.mark_conflict();
                false
            }
            Fact::ReceiptConflict(_, signoff, targets) => {
                row.proofs.mark_conflict(signoff, &targets);
                false
            }
            Fact::Turn(task) => {
                row.routing.complete_turn(m, at);
                row.routing.read_ended(m, at);
                changed = row.review.writers.record(m)?;
                let mut snapshot = Snapshot::default();
                snapshot.record_turn(&m.body)?;
                if let Some(history) = snapshot.tasks.remove(&task) {
                    row.work.writers.extend(history.writers);
                }
                self.judge_or_keep(hub, row, m).await?;
                let wait = row.deferred.as_ref();
                let completed = wait.is_some_and(|wait| wait.completed(m, at));
                if completed && let Some(step) = &mut row.pending {
                    step.complete(at);
                    row.deferred = None;
                    false
                } else {
                    completed
                }
            }
            Fact::Lander(a) => {
                // A drop names the queue's entry, not when it was asked for.
                if let Some(request) = &a.request
                    && matches!(a.what, crate::lander::What::Status(..))
                {
                    row.refusals.asked(request, a.at());
                }
                let now = row.review.visit();
                row.refusals.dropped(&a, now.as_ref());
                row.refusals.hear(&a, now.as_ref());
                row.review.lander_tier(&a);
                row.routing.answered(&a);
                false
            }
            Fact::Closed(_, Some(landing)) if row.closing.retires(landing.pr) => {
                row.review.hold_former(at, landing);
                false
            }
            Fact::Closed(_, Some(landing)) if row.of_before(at, &landing) => {
                row.review.hold_former(at, landing);
                false
            }
            Fact::Closed(_, Some(landing)) => {
                match row.lands(hub, &landing).await? {
                    Lands::Refused(why) => return Ok(Handled::Refused(why.into())),
                    Lands::Early => {
                        row.review.hold(at, landing);
                        changed = true;
                    }
                    Lands::Ends => {
                        journal.end(hub, (at, at), Some(landing)).await?;
                    }
                }
                false
            }
            Fact::Closed(_, None) => {
                changed = row.review.issue_state.close(at, &m.body["closed_at"]);
                if row.review.over() {
                    changed |= row.reconcile_pulls(hub).await?;
                }
                if row.review.over() {
                    journal.end(hub, (at, at), None).await?;
                }
                false
            }
            Fact::Reopened(_) => {
                changed = row.review.issue_state.open(at);
                if !changed {
                    return Ok(Handled::Done);
                }
                false
            }
            Fact::Blocked(_) => {
                self.judge_or_keep(hub, row, m).await?;
                false
            }
            // It goes back to its worker, whose document has to show it bound.
            Fact::NotRun(work) if work.refused_change() => {
                self.judge_or_keep(hub, row, m).await?;
                false
            }
            Fact::NotRun(work) => {
                Box::pin(self.not_run(hub, row, at, *work)).await?;
                false
            }
            Fact::Tested(_, run) => {
                if routing::tested::keep(&mut row.routing.tested, *run) {
                    journal.save(hub, revision).await?;
                }
                return Ok(Handled::Done);
            }
            Fact::Said(_, said) => {
                row.routing.said(*said, tuning.escalation_bytes);
                false
            }
            Fact::Done(w, ask) => {
                journal.end_ask(&w, &ask);
                false
            }
            Fact::Labelled(_, _) if row.review.seen(&m.env.id) => {
                return Ok(Handled::Done);
            }
            Fact::Labelled(_, _) if !at.newer(&row.labelled()) => {
                row.review.issue(
                    &m.env.id,
                    serde_json::from_value(m.body["names"].clone())?,
                    false,
                );
                changed = true;
                false
            }
            Fact::Labelled(_, class) => {
                row.label(at, m.env.id.clone());
                row.work.risk = Requirement::risk(&serde_json::from_value::<Vec<String>>(
                    m.body["names"].clone(),
                )?);
                changed = true;
                row.review.issue(
                    &m.env.id,
                    serde_json::from_value(m.body["names"].clone())?,
                    true,
                );
                row.work.class = class;
                if let Some(step) = &mut row.pending {
                    // A label cannot displace the pending step or its wait.
                    // Keep the last complete class only for a possible write.
                    if step.choice.is_ok() {
                        step.incomplete_labels = class.is_none();
                        row.work.class = class.or(previous_class);
                    }
                    false
                } else {
                    true
                }
            }
            // Judge the covered history again and publish the step; route
            // below rechecks the task, head, rules and reservations. A task
            // that waited for its document is due its worker now.
            Fact::Wake(_) => {
                changed = true;
                woken = row.awaits.is_some() && row.pending.is_none();
                woken
            }
            // A `Retry` wait record's `until` arrived (waiting/due.rs). Recheck
            // admission only while the task still waits to start; a staffed or
            // control-seat task with `awaits` is routed below without clearing
            // `awaits` in `admit`.
            Fact::WaitAgain(_) => {
                changed = true;
                woken = row.wants_room && !row.begun() && row.pending.is_none();
                woken
            }
            // An implementor that was still to be cleared when the issue was
            // opened again can be bound now.
            Fact::Cleared(w) => {
                woken = w.role == "impl" && row.wants_room && row.pending.is_none();
                woken
            }
            // Nothing new is known. The route below tries the ask again.
            Fact::Again(_) => false,
            Fact::Rules(_)
            | Fact::Limited(_)
            | Fact::Allowance
            | Fact::Reading(_)
            | Fact::HelperAsked(_)
            | Fact::Other
            | Fact::Landed(_)
            | Fact::Bound(..)
            | Fact::StepAgain(_)
            | Fact::BindAgain(_)
            | Fact::Answered(_)
            | Fact::Asked(_) => {
                return Ok(Handled::Done);
            }
        };
        changed |= journal.take_landings(hub, at).await?.is_some();
        if attempt && replay {
            // The room is offered once, when all is folded.
            journal.row.wants_room = true;
        } else if attempt {
            attempt = Box::pin(self.admit(hub, &mut journal, (at, woken), previous_class))
                .await?
                .is_some();
            // A wait-again look that hits the exact same admission refusal
            // publishes no second park decision; `journal.save` below advances
            // the wait record's `until` and `tries`.
            if wait_again
                && journal.row.closing.replayed != trigger
                && let Some(refusal) = journal
                    .row
                    .pending
                    .as_ref()
                    .and_then(|step| step.choice.as_ref().err())
                && refusal.word().is_some()
                && refusal.word() == before_parked
            {
                journal.row.repo_full = refusal.cause == Some(crate::Cause::RepoFull);
                journal.row.pending = None;
            }
        }
        let row = &mut *journal.row;
        if (changed || attempt) && !replay && !row.work.ended && row.review.active() {
            let scope = shared.then(|| crate::review::scope(&task));
            let rules = self.reading.rules(hub).await?;
            row.review
                .refresh(&task, trigger, scope, &rules.rules, &self.landing);
        }
        let mut revision = journal.save(hub, revision).await?;
        // Before anything below can end this delivery.
        if !replay {
            self.tell_controller(hub, &mut journal, &mut revision)
                .await?;
        }
        if journal
            .row
            .review
            .step
            .as_ref()
            .is_some_and(|step| step.trigger == trigger)
        {
            self.publish_review(hub, &journal.row).await?;
        }
        if journal.row.work.ended {
            if journal.row.reopens() {
                self.reopen(hub, &mut journal, &mut revision, trigger)
                    .await?;
            } else {
                self.close_out(hub, &mut journal, &mut revision).await?;
            }
            return Ok(Handled::Done);
        }
        if journal
            .row
            .pending
            .as_ref()
            .is_some_and(|p| p.delivery().is(&at))
        {
            let done = self.try_finish(hub, &mut journal, revision, false, None, trigger);
            // With no answer the event is done, and the bind is tried again.
            return Ok(done.await?.map_or(Handled::Done, |(outcome, _)| outcome));
        }
        Ok(Handled::Done)
    }

    pub(super) async fn take(&self, hub: &dyn Hub, m: &Message) -> Handled {
        let facts = match self.read(hub, m).await {
            Ok(facts) => facts,
            Err(outcome) => return outcome,
        };
        for (m, fact) in facts {
            *self.given.lock().unwrap() = Some(m.clone());
            let touched = touch::touched(&m, &fact);
            // Boxed, as each large step below it: a debug build must fit in
            // the stack of a test's thread.
            match self.boxed_handle_fact(hub, &m, fact).await {
                Ok(Handled::Done) => {
                    if let Err(e) = boxed(|| self.wake_for_pull(hub, &m)).await {
                        return Handled::Stuck(e.to_string());
                    }
                    let left = match Box::pin(left_free(hub, &self.reading, &m)).await {
                        Ok(left) => left,
                        Err(e) => return Handled::Stuck(e.to_string()),
                    };
                    if (left != Left::Nothing || moved(&m))
                        && let Err(e) =
                            Box::pin(self.fill_moved(hub, m.place.seq, left, touched)).await
                    {
                        return Handled::Stuck(e.to_string());
                    }
                    if let Err(e) = seats::taken_up(hub, &m).await {
                        return Handled::Stuck(e.to_string());
                    }
                }
                Ok(outcome) => return outcome,
                Err(e) => return Handled::Stuck(e.to_string()),
            }
        }
        Handled::Done
    }
}
