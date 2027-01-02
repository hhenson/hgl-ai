use super::*;

// Refuse from the reading only when the task already has exactly that
// refusal. A possible start, a changed wait or anything to recover goes
// through the journal and the usual freshness checks.
pub(super) struct Room {
    places: Snapshot,
    accounts: Accounts,
    full: bool,
    spent: BTreeSet<allowance::Offered>,
    /// The word of each refusal, and whether the repository is full, by all of a task that
    /// a pick goes by. Tasks that are alike there get one pick while the room stands.
    refused: BTreeMap<String, (Option<For>, bool)>,
}

/// Whether a hold or a wait names this very task, so that no other is like it.
fn named_alone(places: &Snapshot, rules: &Rules, task: &Task) -> bool {
    let issue = |of: &Value| of["issue"].as_u64() == Some(task.issue);
    let holds = &rules.dispatch_hold.holds;
    places.waiting_offers.contains_key(task)
        || holds
            .iter()
            .any(|hold| issue(&hold["covers"]["task"]) || issue(&hold["covers"]["seat"]))
}

impl Handling<'_> {
    async fn room(&self, hub: &dyn Hub, rules: &RulesAt, first: &Row) -> Result<Option<Box<Room>>> {
        // Use the pool's reservations without moving a candidate into it.
        // The first candidate has no seat. Restore every other worker
        // and its claims, then put each candidate's work in separately.
        let Some(mut j) = self.reading.reservations(hub).await? else {
            return Ok(None);
        };
        *j.row = Row::new(&first.task);
        let mut places = j.taken(hub).await?;
        self.reading.slots(hub, &mut places).await?;
        let accounts = self
            .accounts(hub, rules.rules.clone(), first, &mut places)
            .await?;
        places.tasks.remove(&j.row.task);
        let full = accounts
            .rules
            .tasks_in_hand
            .is_some_and(|n| places.in_hand().len() >= n);
        let spent = accounts
            .rules
            .spent(&accounts.usage, &accounts.signed_out, accounts.now);
        Ok(Some(Box::new(Room {
            places,
            accounts,
            full,
            spent,
            refused: BTreeMap::new(),
        })))
    }

    /// Some(full) if neither the word nor the usage watch would change. With
    /// `renews`, one that waits for an allowance is tried in any case: its wake can be
    /// out, and only a new try asks for the next.
    pub(super) async fn still_waiting(
        &self,
        hub: &dyn Hub,
        rules: &RulesAt,
        task: &Task,
        (trigger, renews): (u64, bool),
        room: &mut Option<Box<Room>>,
    ) -> Result<Option<bool>> {
        let row = self.reading.row(hub, task).await?;
        let Some(class) = row.work.class else {
            return Ok(None);
        };
        if row.parked.is_none()
            || row.pending.is_some()
            || row.begun()
            || row.work.ended
            || row.awaits.is_some()
            || row.deferred.is_some()
            || (renews && row.short.is_some())
            || !row.refused_offers.is_empty()
            || row.closing.replayed == trigger
            || row.routing.landed.is_some()
            || !row.questions.is_empty()
            || !row.wants_room
        {
            return Ok(None);
        }
        // A later fold can hide a relabel. An existing seat can have
        // history that the shared snapshot of live workers leaves out.
        let tasks = self.reading.task_docs(hub).await?;
        let docs = tasks.of(task);
        let [state] = docs.as_slice() else {
            return Ok(None);
        };
        let v = &state.value;
        if !v["queue"].is_object()
            || v["withdrawn"] == true
            || v.get("closed_at").is_some()
            || v.get("landed").is_some()
            || !tasks.caught_up(task, row.labelled())
            || v["folded"]["place"] != row.work.labels_at
            || row.label_id.is_none()
            || v["folded"]["id"].as_str() != row.label_id.as_deref()
            || self
                .reading
                .seat_documents(hub)
                .await?
                .of(task)
                .next()
                .is_some()
            || !row.asks_owner(hub, &self.reading).await?.is_empty()
        {
            return Ok(None);
        }
        if room.is_none() {
            *room = boxed(|| self.room(hub, rules, &row)).await?;
        }
        let Some(room) = room else { return Ok(None) };
        let s = &mut room.places;
        if s.unread.contains_key(task)
            || s.slots.contains(task)
            || row.control(s).is_some()
            || s.pending.keys().any(|worker| &worker.task == task)
        {
            return Ok(None);
        }
        let labels = tasks.labels(task, row.labelled());
        let alike = (!named_alone(s, &room.accounts.rules, task))
            .then(|| {
                let w = &row.work;
                let own = (class, w.risk, &w.writers, &w.asks, &w.prior);
                serde_json::to_string(&(&task.repo, own, &labels))
            })
            .transpose()?;
        let known = alike.as_ref().and_then(|alike| room.refused.get(alike));
        let (word, repo_full) = match known {
            Some(known) => *known,
            None => {
                self.kept.judges(|j| j.picked += 1);
                s.tasks.insert(task.clone(), row.work.clone());
                if let Some(labels) = labels {
                    s.labels.insert(task.clone(), labels);
                }
                let pool = room.accounts.pool(s);
                let choice = pool.recommend(&task.worker("impl"), class, Request::Bind, None);
                s.tasks.remove(task);
                s.labels.remove(task);
                let Err(why) = choice else { return Ok(None) };
                let found = (why.word(), why.cause == Some(crate::Cause::RepoFull));
                if let Some(alike) = alike {
                    room.refused.insert(alike, found);
                }
                found
            }
        };
        // Without a place no allowance helps, as in `recommend`.
        let none = BTreeSet::new();
        if word != row.parked
            || repo_full != row.repo_full
            || !row.short_of(if room.full || repo_full {
                &none
            } else {
                &room.spent
            })
        {
            return Ok(None);
        }
        Ok(Some(room.full))
    }
}

/// Whether a worker was bound anew, which frees its place on the account that
/// it had. A first binding frees none.
pub(super) fn moved(m: &Message) -> bool {
    let b = &m.body;
    m.env.kind == "evt.bridge.seat"
        && b["state"] == "bound"
        && b["seat"]["kind"] == "worker"
        && b["binding"]["number"].as_u64().is_some_and(|n| n > 1)
}

/// What an event leaves free for other tasks.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Left {
    Nothing,
    /// The places kept for its reviews: the task is parked.
    Reviews,
    /// Its place in `tasks_in_hand` too: it waits for the owner.
    Task,
}

/// What the end of this turn, or this new question, leaves free.
pub(super) async fn left_free(hub: &dyn Hub, reading: &Reading, m: &Message) -> Result<Left> {
    let b = &m.body;
    let task = if let Some(task) = crate::question::asked(m) {
        task
    } else if m.env.kind == "evt.bridge.turn"
        && b["phase"] != "started"
        && b["seat"]["kind"] == "worker"
        && let Ok(w) = Worker::deserialize(&b["seat"])
    {
        w.task
    } else {
        return Ok(Left::Nothing);
    };
    let mut s = reading.seats(hub, &[&task]).await?;
    let row = Row::newest(hub, &task).await?;
    if !row.asks_owner(hub, reading).await?.is_empty() {
        s.asked.insert(task.clone());
    }
    if s.waits_for_owner(&task) {
        return Ok(Left::Task);
    }
    s.set_aside(&task, &row.work.prior, row.reopened());
    if row.work.ended || s.bindings(&task.worker("impl")).next().is_none() {
        return Ok(Left::Nothing);
    }
    s.tasks.insert(task, row.work.clone());
    let rules = reading.rules(hub).await?;
    let stand = reading.stand(hub, &row, &s, &rules.rules).await?;
    Ok(if stand == Stand::Parked {
        Left::Reviews
    } else {
        Left::Nothing
    })
}

/// A concurrent rotation invalidates a read of all rows.
pub(super) async fn unmoved(hub: &dyn Hub, read: Revision) -> Result<()> {
    let now = hub.doc_get(KEY).await?;
    ensure!(
        now.is_some_and(|now| now.revision == read),
        "pool moved during selection"
    );
    Ok(())
}

impl Handling<'_> {
    /// Whether an open question to the owner holds the task. It is listed for the
    /// answer, and a decision names the questions once: at the `start` that they
    /// stop, or for work in hand. The caller saves the row.
    pub(super) async fn hold(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        trigger: u64,
        start: bool,
    ) -> Result<bool> {
        use crate::question;
        let open = row.asks_owner(hub, &self.reading).await?;
        question::set(hub, &self.reading, &row.task, trigger, &open).await?;
        if open.is_empty() {
            // Whatever it waits for next is news, also a word of the owner's.
            if !row.questions.is_empty() && row.parked == Some(For::Owner) {
                row.parked = None;
            }
            row.questions.clear();
            return Ok(false);
        }
        if (start || row.begun()) && row.questions != open {
            question::tell(hub, &row.task, trigger, &open, start).await?;
            row.questions = open;
        }
        if start {
            row.parked = Some(For::Owner);
        }
        Ok(true)
    }

    /// List a task for its next try, whose seat document cannot be read.
    pub(super) async fn read_later(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
        Unreadable(why): &Unreadable,
    ) -> Result<()> {
        let why = crate::redact::single_line(why, self.tuning.get().escalation_bytes);
        if again::unread(hub, task, trigger, self.step_due(hub), &why).await? {
            self.sync_wait(hub, task).await?;
        }
        Ok(())
    }

    /// List a bind that got no answer for its next try, or a task whose seat
    /// document cannot be read. Any other error stays.
    pub(super) async fn bind_later(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
        e: anyhow::Error,
    ) -> Result<()> {
        if let Some(unread) = e.downcast_ref::<Unreadable>() {
            return self.read_later(hub, task, trigger, unread).await;
        }
        let Some(Unanswered { host, why, asked }) = e.downcast_ref() else {
            return Err(e);
        };
        let at = self.step_due(hub);
        let affected = again::unanswered(hub, task, trigger, at, (host, why, *asked)).await?;
        self.sync_waits(hub, &affected).await
    }

    /// Whether this error or any cause in its chain is a [`HubError`].
    fn is_hub_error(e: &anyhow::Error) -> bool {
        e.chain().any(|cause| cause.is::<HubError>())
    }

    /// List a task for its next try whose route failed for a non-hub error.
    pub(super) async fn fault_later(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
        e: &anyhow::Error,
    ) -> Result<()> {
        let tuning = self.tuning.get();
        let why = crate::redact::single_line(&format!("{e:#}"), tuning.escalation_bytes);
        if again::fault(
            hub,
            task,
            trigger,
            self.step_due(hub),
            &why,
            tuning.step_tries,
        )
        .await?
        {
            self.sync_wait(hub, task).await?;
        }
        Ok(())
    }

    /// List a task for its next try after a failed route. `Unreadable` and
    /// `Unanswered` keep their own entries; any other error with no [`HubError`]
    /// in its chain is listed as a route fault. A [`HubError`] stays `Stuck`.
    pub(super) async fn route_later(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
        e: anyhow::Error,
    ) -> Result<()> {
        match self.bind_later(hub, task, trigger, e).await {
            Ok(()) => Ok(()),
            Err(e) if !Self::is_hub_error(&e) => self.fault_later(hub, task, trigger, &e).await,
            Err(e) => Err(e),
        }
    }

    /// The task waits for no bridge now, unless a bind of it is still open. Its
    /// entry is due at once: `bind_again` takes it off and offers the room.
    pub(super) async fn bind_over(&self, hub: &dyn Hub, task: &Task) -> Result<()> {
        if again::lists(&BIND, hub, task).await? && !Row::newest(hub, task).await?.binds() {
            let affected = again::over(hub, task).await?;
            self.sync_waits(hub, &affected).await?;
        }
        Ok(())
    }

    /// After a route succeeds: clear any prior route fault for `task`, else
    /// mark an answered bind over once no bind remains open. Returns whether
    /// `task`'s wait record was already synced.
    pub(super) async fn route_over(&self, hub: &dyn Hub, task: &Task) -> Result<bool> {
        let Some(fault) = again::listed(&BIND, hub, task).await? else {
            return Ok(false);
        };
        let affected = if fault {
            if again::clear_fault(hub, task).await? {
                vec![task.clone()]
            } else {
                Vec::new()
            }
        } else if !Row::newest(hub, task).await?.binds() {
            again::over(hub, task).await?
        } else {
            Vec::new()
        };
        let synced = affected.contains(task);
        self.sync_waits(hub, &affected).await?;
        Ok(synced)
    }

    /// Try a bind again that got no answer. With none again it waits on, and
    /// holds back nothing else.
    pub(super) async fn bind_again(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
        mut touched: BTreeSet<touch::Key>,
    ) -> Result<()> {
        if let Some(host) = again::host_of(hub, task).await? {
            touched.insert(touch::Key::Host(host));
        }
        let reads = self.tuning.get().history_reads;
        let (mut j, mut rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
        let add_hosts = |touched: &mut BTreeSet<touch::Key>, row: &Row| {
            if let Some(pick) = row.pending.as_ref().and_then(|p| p.choice.as_ref().ok()) {
                touched.insert(touch::Key::Host(pick.binding.host.clone()));
            }
            for binding in row
                .refused_offers
                .iter()
                .map(|offer| &offer.binding)
                .chain(row.routing.reviewers())
            {
                touched.insert(touch::Key::Host(binding.host.clone()));
            }
        };
        add_hosts(&mut touched, &j.row);
        if j.row.work.ended {
            touched.insert(touch::Key::Hand);
            // One that was opened again is still ended only if something held
            // that up. Any other can still owe what its end left open.
            if let Some(mut at) = rev {
                let done = if j.row.reopens() {
                    Box::pin(self.reopen(hub, &mut j, &mut at, trigger)).await
                } else {
                    match Box::pin(self.close_out(hub, &mut j, &mut at)).await {
                        Ok(Some(silent)) => Err(silent.into()),
                        Ok(None) => Ok(()),
                        Err(e) => Err(e),
                    }
                };
                if let Err(e) = done {
                    return self.bind_later(hub, task, trigger, e).await;
                }
                (j, rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
                add_hosts(&mut touched, &j.row);
            }
        }
        // The route below takes up a repeated request and a review.
        let own = j.row.open_step().is_some_and(|p| p.resent.is_none());
        if let Some(rev) = rev.filter(|_| own) {
            touched.insert(touch::Key::Hand);
            let offer = Some(trigger);
            let done = self.try_finish(hub, &mut j, rev, true, offer, trigger);
            let Some((_, rev)) = done.await? else {
                return Ok(());
            };
            self.park(hub, &mut j, rev).await?;
        }
        Box::pin(self.route(hub, task, trigger)).await?;
        // Unless the route has listed it anew.
        if !again::held(&BIND, hub).await?.contains(task) {
            // One that the route could not come to is tried again. Its host is
            // not known to be silent any more.
            let row = Row::newest(hub, task).await?;
            add_hosts(&mut touched, &row);
            let mut seats = self.reading.seats(hub, &[task]).await?;
            for (worker, history) in &seats.workers {
                if worker.task == *task
                    && let Some(binding) = &history.current
                {
                    touched.insert(touch::Key::Host(binding.host.clone()));
                }
            }
            let unread = seats.unread.remove(task);
            if let Some(why) = unread.filter(|_| !row.work.ended) {
                // The entry stays as long as the fault does.
                self.read_later(hub, task, trigger, &Unreadable(why))
                    .await?;
            } else {
                let later = row
                    .binds()
                    .then(|| again::Later::Record(self.step_due(hub)));
                if again::set(&BIND, hub, task, trigger, later).await? {
                    self.sync_wait(hub, task).await?;
                }
            }
        }
        if !touched.iter().any(|key| matches!(key, touch::Key::Host(_))) {
            touched.insert(touch::Key::any_host());
        }
        // A host that answers again can take what was refused for it.
        let look = Look::all().touched(touched);
        self.route_reviews(hub, trigger, look, Some(task), None)
            .await?;
        Box::pin(self.fill_room(hub, trigger, false)).await
    }

    /// Offer what an event left free, or the place that a worker left on its old
    /// account, to what waits for one: first the reviews of work in hand, then new
    /// tasks. A task that waits for a place of `tasks_in_hand` can have another
    /// word, as where its account is spent too.
    pub(super) async fn fill_moved(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        left: Left,
        touched: BTreeSet<touch::Key>,
    ) -> Result<()> {
        let Some((all, _)) = self.reading.rows(hub).await? else {
            return Ok(());
        };
        let reviews = all.iter().any(|r| r.routing.waits_for_room());
        let room = |r: &Row| r.wants_room && (left == Left::Task || r.parked == Some(For::Room));
        // The review of a landed change is not among the reviews above.
        let landed = |r: &Row| {
            r.routing.landed.is_some()
                && r.routing.quota.is_some()
                && (left != Left::Reviews || r.routing.waits_for_room())
        };
        let starts = all.iter().any(|r| room(r) || landed(r));
        if reviews {
            let look = Look::all().touched(touched);
            self.route_reviews(hub, trigger, look, None, None).await?;
        }
        if starts {
            Box::pin(self.fill_room(hub, trigger, false)).await?;
        }
        Ok(())
    }

    pub(super) fn unassigned(&self, at: u64, why: &str, offered: bool) -> Unassigned {
        Unassigned {
            at,
            at_in: None,
            why: crate::redact::single_line(why, self.tuning.get().escalation_bytes),
            offered,
            admission: None,
            told: false,
            review: false,
            turn: false,
        }
    }

    /// Put a refused bind, or a reviewer not asked again, on record, once.
    pub(super) async fn park(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: Revision,
    ) -> Result<Revision> {
        let Some(owed) = j.row.unassigned.as_mut().filter(|u| !u.told) else {
            return Ok(rev);
        };
        if owed.turn {
            crate::wake::not_given(hub, &j.row.task, owed.at, &owed.why).await?;
        } else if owed.review {
            crate::wake::unasked(hub, &j.row.task, owed.at, &owed.why).await?;
        } else {
            crate::wake::unassigned(hub, &j.row.task, owed.at, owed.admission, &owed.why).await?;
        }
        owed.told = true;
        j.save(hub, Some(rev)).await
    }

    pub(super) async fn resolve(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        revision: &mut Revision,
        retry: bool,
    ) -> Result<Handled> {
        // Commit the removal only on a definite outcome. A timeout can
        // still mean the bridge wrote the binding.
        let step = journal.row.pending.as_ref().context("missing step")?;
        let decision = step.decision_event();
        let published = self
            .kept
            .on_record_as(hub, &decision, None, "decision id already used")
            .await?;
        if published.is_none()
            && let Ok(pick) = &step.choice
        {
            let bind = step.request().of_life(journal.row.life());
            if step.asked.is_none()
                && again::waits_for_host(hub, &journal.row.task, &pick.binding.host).await?
            {
                return Err(Unanswered::known(&bind).into());
            }
            let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds().into());
            let request = bind.bind();
            let id = request.id.clone().unwrap();
            let Answer::Reply(answer) = self.reading.ask(hub, request, until).await? else {
                return Err(Unanswered::of(&bind).into());
            };
            let (reply_id, reply) = Reply::of(&answer.body).context("invalid bridge reply")?;
            ensure!(id == reply_id, "bind reply id mismatch");
            match reply.state {
                State::Done => (),
                State::Accepted => bail!("bind not complete"),
                State::Refused => {
                    let reason = reply.reason.unwrap_or_else(|| "bind refused".into());
                    if retry
                        && step.offer_revision.is_some()
                        && bind.choice_refused(&reason)
                        && journal
                            .row
                            .rejected_bind
                            .as_ref()
                            .is_none_or(|(id, _)| *id != bind.id)
                    {
                        journal.row.rejected_bind = Some((bind.id.clone(), reason.clone()));
                        *revision = journal.save(hub, Some(*revision)).await?;
                    }
                    let mut evidence = reconcile(
                        (hub, &self.reading),
                        &bind,
                        &reason,
                        &mut journal.row.deferred,
                    )
                    .await?;
                    if retry && evidence == Evidence::Unknown {
                        // A void can outlive the running turn. Save its wait
                        // alongside the pending step before asking the bridge.
                        if journal.row.deferred.is_some() {
                            *revision = journal.save(hub, Some(*revision)).await?;
                        }
                        // The earlier write can still win the race. Only a
                        // durable void fences its number. A done reply can
                        // also mean the bridge found the original binding.
                        let until = hub.clock().now()
                            + chrono::Duration::seconds(self.bind_seconds().into());
                        let answer = self.reading.ask(hub, bind.void(), until).await?;
                        evidence = reconcile(
                            (hub, &self.reading),
                            &bind,
                            &reason,
                            &mut journal.row.deferred,
                        )
                        .await?;
                        if evidence == Evidence::Unknown
                            && matches!(answer, Answer::NoAnswer { .. })
                        {
                            return Err(Unanswered::of(&bind).into());
                        }
                        ensure!(evidence != Evidence::Unknown, "waiting for binding or void");
                    }
                    if evidence != Evidence::Written {
                        let rejected = journal
                            .row
                            .rejected_bind
                            .take()
                            .filter(|(id, _)| *id == bind.id);
                        let choice_refused = rejected.is_some() || bind.choice_refused(&reason);
                        let reason = rejected.map_or(reason, |(_, reason)| reason);
                        let reason = match &pick.binding.effort {
                            Some(effort) if !reason.contains(&format!("effort {effort}")) => {
                                format!("{reason} (requested effort {effort})")
                            }
                            _ => reason,
                        };
                        journal
                            .reservations
                            .retain(|(w, b)| w != &step.worker || b != &pick.binding);
                        if step.incomplete_labels && !step.in_place() {
                            journal.row.work.class = None;
                        }
                        // Nothing of its own tries this task again. After an
                        // operator's step it waits as it did before, and a
                        // worker that is bound has its place.
                        if let Some(asked) = &step.asked {
                            let limit = self.tuning.get().escalation_bytes;
                            let why = journal.row.bind_refusal(&asked.request, &reason, limit);
                            journal.row.refused_binds.insert(asked.request.clone(), why);
                        } else if !step.in_place() {
                            journal.row.wants_room = journal.row.deferred.is_none();
                            // A fenced request or an active turn says nothing
                            // about whether the bridge takes this mix choice.
                            if (choice_refused || (!retry && evidence == Evidence::Unknown))
                                && journal.row.deferred.is_none()
                                && let Some(revision) = step.offer_revision
                            {
                                journal.row.refused_offers.push(RefusedOffer {
                                    binding: pick.binding.clone(),
                                    revision,
                                });
                            }
                            // Admission succeeded. No earlier admission wait
                            // describes the bridge's refusal to bind.
                            journal.row.parked = None;
                            journal.row.repo_full = false;
                        }
                        journal.row.pending = None;
                        return Ok(Handled::Refused(reason));
                    }
                }
            }
        }
        if published.is_none() {
            self.kept.publish(hub, decision).await?;
        }
        journal.row.parked = step.choice.as_ref().err().and_then(Refusal::word);
        journal.row.repo_full =
            step.choice.as_ref().err().and_then(|r| r.cause) == Some(crate::Cause::RepoFull);
        if step.choice.is_ok() {
            // Also where a note that waits goes with it.
            journal.row.waits.end_of(&step.worker.role);
        }
        if let Some(kept) = step.keeps() {
            // Older rows went by the decision that bound the worker, which is
            // another now.
            journal.row.last_note.get_or_insert_with(|| kept.to_owned());
        } else if step.choice.is_ok() {
            // The note can outlive JetStream's duplicate window.
            let note = step.note();
            let seat = step.worker.seat();
            let sent = self
                .kept
                .on_record_as(hub, &note, Some(&seat), "assignment id already used")
                .await?;
            // The bind stands, but a request that was overtaken while it was open
            // does not follow it (#6593). One that is out does.
            let resent = step.resent.as_deref().filter(|_| sent.is_none());
            let overtaken = resent.is_some_and(|r| journal.row.overtaken(r));
            if !overtaken {
                if journal.row.last_note != note.id {
                    // As after the operator's word to the author.
                    journal.row.routing.other_reason();
                }
                journal.row.last_note = note.id.clone();
            }
            if sent.is_none() && !overtaken {
                self.notes.send(hub, &seat, note).await?;
            }
        }
        if step.choice.is_ok() {
            journal.row.wants_room = false;
            journal.row.awaits = None;
            journal.row.short = None;
            journal.row.spent = None;
            journal.row.refused_offers.clear();
        }
        journal.row.pending = None;
        journal.row.rejected_bind = None;
        journal.row.deferred = None;
        Ok(Handled::Done)
    }

    /// The accounts as a worker that is bound already is picked for by them, with
    /// the task's own work and its ends in the snapshot.
    pub(super) async fn accounts(
        &self,
        hub: &dyn Hub,
        rules: std::sync::Arc<Rules>,
        row: &Row,
        s: &mut Snapshot,
    ) -> Result<Accounts> {
        s.tasks.insert(row.task.clone(), row.work.clone());
        let review = Some((&self.landing, self.tuning.get()));
        let reading = &self.reading;
        reading.restore(hub, &row.task, s, &rules, review).await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting) = allowance::state(hub).await?;
        s.waiting_offers = waiting;
        Ok(Accounts {
            rules,
            usage,
            signed_out,
            now: hub.clock().now(),
        })
    }

    pub(super) async fn recommend(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
        class: Complexity,
        s: &mut Snapshot,
        refused: &mut Vec<RefusedOffer>,
    ) -> Result<(
        Result<crate::Recommendation, Refusal>,
        Option<crate::events::OfferRevision>,
    )> {
        self.kept.judges(|j| j.picked += 1);
        let rules_at = self.reading.pick_rules(hub).await?;
        let (at, rules) = (rules_at.revision, &rules_at.rules);
        self.reading
            .restore(
                hub,
                &worker.task,
                s,
                rules,
                Some((&self.landing, self.tuning.get())),
            )
            .await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting, changes) = allowance::admission_state(hub).await?;
        s.waiting_offers = waiting;
        let revision = |binding: &Binding| {
            let login = allowance::Login::from(binding);
            let change = changes.get(&login).copied().unwrap_or_default();
            crate::events::OfferRevision(at, change.seq, change.origin)
        };
        refused.retain(|offer| offer.revision.matches(revision(&offer.binding)));
        let now = hub.clock().now();
        let pool = Pool {
            rules,
            snapshot: s,
            usage: &usage,
            signed_out: &signed_out,
            now,
        };
        let choice = pool.recommend_admission(worker, class, |binding| {
            refused.iter().any(|offer| {
                let old = &offer.binding;
                old.host == binding.host
                    && old.account == binding.account
                    && old.model == binding.model
                    && old.effort == binding.effort
            })
        });
        // Without a place no allowance helps, and an end offers the place.
        let short = choice.is_err()
            && pool
                .check_admission(&worker.task, &pool.snapshot.in_hand())
                .is_ok();
        s.spent = if short {
            rules.spent(&usage, &signed_out, now)
        } else {
            BTreeSet::new()
        };
        let offered = choice.as_ref().ok().map(|pick| revision(&pick.binding));
        Ok((choice, offered))
    }

    pub(super) async fn ready(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        (at, freed): (At, bool),
        s: &mut Snapshot,
    ) -> Result<Option<Step>> {
        let trigger = at.seq;
        if self.landing.followed(&row.task.repo) {
            // Offered with the others once the settings serve it.
            row.wants_room = true;
            return Ok(None);
        }
        let mut queued = None;
        // A skipped label can occupy any place before this turn. The end of
        // another task, or a wake, is no event of this one.
        let turn = if freed { 0 } else { trigger.saturating_sub(1) };
        let due = row.work.labels_at.max(turn);
        let tasks = self.reading.slots(hub, s).await?;
        for doc in tasks.of(&row.task) {
            // State names no EVT with its place. A document from before that of
            // the label was made has yet to show it, whatever its place.
            let before = row.labels_in.is_some_and(|evt| evt.after(doc.created));
            let doc = &doc.value;
            let folded = &doc["folded"];
            let place = folded["place"].as_u64().context("missing state place")?;
            if place < due || before {
                row.await_state(due);
                return Ok(None);
            }
            queued = Some(
                doc["queue"].is_object()
                    && doc["withdrawn"] != true
                    && doc.get("closed_at").is_none()
                    && doc.get("landed").is_none(),
            );
            if queued == Some(true) {
                let anchor = (
                    row.work.labels_at,
                    row.label_id.as_deref().context("missing label id")?,
                );
                let through = (place, folded["id"].as_str().context("missing folded id")?);
                // A label read again for a new lifetime is folded, and
                // can come after the event that lets the task in.
                let known = if freed { row.work.labels_at } else { 0 };
                for label in
                    crate::timeline::labels(hub, &row.task, anchor, through, &row.review).await?
                {
                    // A later trigger will handle its own labels. Recover
                    // any intervening label skipped before this turn.
                    if label.at.seq > trigger.max(known) {
                        return Ok(None);
                    }
                    row.work.risk = Requirement::risk(&label.names);
                    row.review.issue(&label.id, label.names, true);
                    row.label(label.at, label.id);
                    row.work.class = label.class;
                }
            }
        }
        match queued {
            Some(true) => (),
            Some(false) => return Ok(None),
            None => {
                row.await_state(due);
                return Ok(None);
            }
        }
        let Some(class) = row.work.class else {
            return Ok(None);
        };
        if !self
            .reading
            .rules(hub)
            .await?
            .rules
            .starts(&row.task.repo, row.review.labels())
        {
            row.wants_room = true;
            return Ok(None);
        }
        if row.routing.landed.is_some() {
            // The receipt of the landed change's review offers the room.
            row.wants_room = true;
            return Ok(None);
        }
        if Box::pin(self.hold(hub, row, trigger, true)).await? {
            // Offered with the others once the last question is over.
            row.wants_room = true;
            return Ok(None);
        }
        s.tasks.insert(row.task.clone(), row.work.clone());
        let worker = row.task.worker("impl");
        let (choice, offer_revision) = self
            .recommend(hub, &worker, class, s, &mut row.refused_offers)
            .await?;
        let spent = std::mem::take(&mut s.spent);
        row.short = (!spent.is_empty()).then_some(Short {
            at: trigger,
            spent,
            waiting: BTreeMap::new(),
        });
        Ok(Some(Step {
            trigger,
            trigger_in: at.origin,
            mark: Step::new_mark(at, freed),
            completed: None,
            completed_in: None,
            incomplete_labels: false,
            replay: None,
            delivered_in: None,
            asked: None,
            resent: None,
            moved: None,
            scope: freed.then(|| crate::review::scope(&row.task)),
            worker,
            class,
            choice,
            offer_revision,
        }))
    }

    /// Offer the room that this event made to the tasks that were refused for
    /// want of it: those labelled `priority` first, then by the owner's order of
    /// repositories, then bundles, then in label order (#4552). None of them has
    /// an event of its own to try it again (#3407). One that `start_labels` holds
    /// waits with them until other rules list its labels (#3612).
    ///
    /// `causes`: the event can have changed what the tasks wait for, so each is
    /// tried, also while N is full.
    ///
    /// A bind that gets no answer leaves its task for later, and the others are
    /// still offered the room (#4239).
    pub(super) async fn fill_room(&self, hub: &dyn Hub, trigger: u64, causes: bool) -> Result<()> {
        self.offer_room(hub, trigger, causes, None).await
    }

    pub(super) async fn offer_room(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        causes: bool,
        event: Option<&Message>,
    ) -> Result<()> {
        let recovery = event.is_some_and(|m| m.env.kind == "evt.coordinator.decision");
        let refused = event.filter(|m| m.body["rule"] == "queue-bind-refused");
        let refused_task = refused.and_then(|m| {
            let about = m.env.about.as_ref()?;
            Some(Task {
                repo: about.repo.clone()?,
                issue: about.issue?,
            })
        });
        let Some((mut all, mut revision)) = self.reading.rows(hub).await? else {
            return Ok(());
        };
        let at = self.place_of(hub, trigger).await?;
        // Work in hand goes before a new task.
        let held = again::held(&BIND, hub).await?;
        let served = |r: &Row| !self.landing.followed(&r.task.repo);
        let resumes = |r: &Row| r.followed && served(r);
        let stopped = all.iter().filter(|r| r.stopped() || resumes(r));
        let stopped = stopped.filter(|r| !held.contains(&r.task));
        let stopped: Vec<_> = stopped.map(|r| r.task.clone()).collect();
        if !recovery && !stopped.is_empty() {
            for task in &stopped {
                Box::pin(self.route(hub, task, trigger)).await?;
            }
            (all, revision) = self.reading.rows(hub).await?.context("missing task pool")?;
        }
        // Also those whose bind was asked for just now.
        let held = again::held(&BIND, hub).await?;
        let rows = all;
        // These need no place, so a full N does not take them off the list.
        let kept = rows
            .iter()
            .filter(|r| served(r))
            .filter_map(|r| Some((r.task.clone(), r.stopped_for_usage()?.clone())));
        let kept: Vec<_> = kept.collect();
        let rules_at = self.reading.rules(hub).await?;
        let (doc, rules) = (&rules_at.doc, &rules_at.rules);
        // What the tasks tried here wait for. It is the whole list, written
        // once at the end: every task that an allowance can help is tried,
        // unless N is full.
        let mut short = allowance::Listed::new();
        let mut tried_refusal = false;
        let mut tried = |row: &Row| {
            tried_refusal |= refused_task.as_ref() == Some(&row.task);
            if let Some(s) = row.waits_for_usage() {
                short.insert(row.task.clone(), s.clone());
            }
        };
        let mut full = false;
        let listed = rows.iter().filter(|r| {
            r.short.is_some() && refused_task.as_ref().is_none_or(|task| *task == r.task)
        });
        let mut listed: BTreeSet<_> = listed.map(|r| r.task.clone()).collect();
        // A cut can have come between a refusal and its park.
        let untold = |r: &&std::sync::Arc<Row>| r.unassigned.as_ref().is_some_and(|u| !u.told);
        let owed = rows.iter().filter(untold);
        let owed: Vec<_> = owed.map(|r| r.task.clone()).collect();
        let mut refused_at = BTreeMap::new();
        for r in &rows {
            if let Some(u) = r.unassigned.as_ref().filter(|u| u.offered) {
                let known = match u.at_in {
                    Some(origin) => Some(origin),
                    None => Origin::left(hub, u.at, r.saved).await?,
                };
                refused_at.insert(r.task.clone(), At::of(u.at, known));
            }
        }
        let due = rows
            .into_iter()
            .filter(|r| !held.contains(&r.task))
            .filter(|r| {
                refused.is_none_or(|m| {
                    refused_task.as_ref() == Some(&r.task)
                        && r.unassigned
                            .as_ref()
                            .is_some_and(|u| u.admission == m.body["trigger"].as_u64())
                })
            })
            .filter(|r| match &r.pending {
                // A cut delivery of this same event left it.
                Some(step) => step.delivery().is(&at),
                None => {
                    let last = refused_at.get(&r.task);
                    last.is_none_or(|last| at.newer(last)) && r.eligible(rules, !served(r))
                }
            });
        let mut due: Vec<_> = due.map(|r| (r, At::default())).collect();
        for (r, label) in &mut due {
            *label = r.label_place(hub).await?;
        }
        let order = ranks(due.iter().map(|(_, label)| *label));
        // An open step holds its place already. Finish it before the full
        // room ends the search below.
        let mut waiting: Vec<_> = due
            .into_iter()
            .map(|(r, label)| {
                let rank = order.iter().find(|(at, _)| at.is(&label));
                let lacks = |name: &str| !crate::tier::has_label(r.review.labels(), name);
                (
                    r.pending.is_none(),
                    lacks("priority"),
                    rules.priority(&r.task.repo),
                    lacks("bundle"),
                    rank.map(|(_, rank)| *rank),
                    r.task.clone(),
                )
            })
            .collect();
        waiting.sort();
        unmoved(hub, revision).await?;
        let reads = self.tuning.get().history_reads;
        for task in owed {
            let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
            let rev = rev.context("missing task pool")?;
            self.park(hub, &mut j, rev).await?;
        }
        let mut room = None;
        // An end or other rules bring no allowance back.
        let renews = causes && event.is_none_or(|m| m.env.kind != "evt.rules.changed");
        for (.., task) in waiting {
            if refused.is_none()
                && let Some(at_limit) = boxed(|| {
                    self.still_waiting(hub, &rules_at, &task, (trigger, renews), &mut room)
                })
                .await?
            {
                tried(&*self.reading.row(hub, &task).await?);
                full |= at_limit;
                if at_limit && !causes {
                    break;
                }
                continue;
            }
            // A due retry no longer appears in held(). Its bind still
            // belongs to #3908 until the retry handler resolves it.
            if recovery && again::lists(&BIND, hub, &task).await? {
                continue;
            }
            // Loading and finishing a step can change the reservations
            // or end the shared reading.
            room = None;
            let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
            let mut rev = rev.context("missing task pool")?;
            let retry = j.row.pending.is_some();
            if recovery
                && j.row
                    .pending
                    .as_ref()
                    .is_some_and(|step| !step.delivery().is(&at))
            {
                // Another writer owns this bind. Only its own delivery or
                // existing retry handler may resolve it.
                continue;
            }
            let mut at_limit = false;
            if !retry {
                // An outstanding state wake, including a renewal recovered
                // by journal load, owns its offer (#5819).
                if recovery && j.row.awaits.is_some() {
                    // The row and the watch list are two durable writes.
                    crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
                    continue;
                }
                if recovery && (!j.row.wants_room || j.row.begun() || j.row.work.ended) {
                    continue;
                }
                if refused.is_none()
                    && let (Some(event), Some(last)) = (event, &j.row.resume)
                    && last.repeats(event, doc)
                {
                    tried(&j.row);
                    continue;
                }
                let class = j.row.work.class;
                let before = j.row.short.is_some();
                let Some(in_hand) = Box::pin(self.admit(hub, &mut j, (at, true), class)).await?
                else {
                    tried(&j.row);
                    continue;
                };
                if event.is_some()
                    && j.row
                        .pending
                        .as_ref()
                        .is_some_and(|step| step.choice.is_ok())
                {
                    // No reservation has escaped. Give a concurrent withdrawal
                    // or rules edit a new reading on redelivery.
                    let docs = self
                        .reading
                        .slots(hub, &mut Snapshot::default())
                        .await?
                        .of(&task);
                    let [state] = docs.as_slice() else {
                        bail!("ambiguous task revision")
                    };
                    ensure!(
                        hub.doc_get(&state.name)
                            .await?
                            .is_some_and(|d| d.revision == state.revision)
                            && hub
                                .doc_get(RULES)
                                .await?
                                .is_some_and(|d| d.revision == doc.revision),
                        "task or rules changed during admission"
                    );
                    if refused.is_none() {
                        j.row.resume = Some(expected::Offer::new(doc, hub.clock().now()));
                    }
                }
                let refused = j.row.pending.as_ref().filter(|s| s.choice.is_err());
                at_limit =
                    refused.is_some() && rules.tasks_in_hand.is_none_or(|limit| in_hand >= limit);
                // One that waits for something else now says so, or the owner
                // would not see that it needs them.
                let word = refused.and_then(|s| s.choice.as_ref().err()?.word());
                let told = word == j.row.parked;
                if let Some(step) = refused
                    && j.row.closing.replayed != trigger
                    && told
                {
                    // Its refusal is on record. Say nothing new, but keep what
                    // it waits for now.
                    let repo_full = step.choice.as_ref().err().and_then(|r| r.cause)
                        == Some(crate::Cause::RepoFull);
                    if before || j.row.short.is_some() || j.row.repo_full != repo_full {
                        j.row.repo_full = repo_full;
                        j.row.pending = None;
                        j.save(hub, Some(rev)).await?;
                    }
                    tried(&j.row);
                    full |= at_limit;
                    if at_limit && !causes {
                        break;
                    }
                    continue;
                }
                rev = j.save(hub, Some(rev)).await?;
                if j.row.pending.is_none() {
                    tried(&j.row);
                    crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
                    continue;
                }
            }
            let offer = Some(trigger);
            let done = self.try_finish(hub, &mut j, rev, retry, offer, trigger);
            if let Some((_, rev)) = done.await? {
                self.park(hub, &mut j, rev).await?;
                tried(&j.row);
            }
            crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
            full |= at_limit;
            if at_limit && !causes {
                break;
            }
        }
        // Without a place no allowance helps. The end that makes one offers it
        // to them all, so none of them waits for an account until then.
        if full {
            listed.extend(std::mem::take(&mut short).into_keys());
            for task in listed {
                let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
                if j.row.short.take().is_some() {
                    j.save(hub, rev).await?;
                }
            }
        }
        if refused.is_some() {
            if let Some(task) = refused_task.filter(|_| tried_refusal) {
                allowance::set(hub, &task, short.get(&task)).await?;
            }
            return Ok(());
        }
        short.extend(kept);
        allowance::replace(hub, &short).await
    }

    /// A park or a refused bind leaves the task waiting for a new offer.
    /// The row keeps only the last refusal, so check both published IDs.
    pub(super) async fn offer_decided(hub: &dyn Hub, task: &Task, at: At) -> Result<bool> {
        let trigger = at.seq;
        let [own, before] = Step::offer_ids(at, task);
        for (id, rule) in [
            (own, "queue-assign"),
            (before, "queue-assign"),
            crate::wake::refused_offer(task, trigger),
        ] {
            let Some(m) = hub.fetch(&id).await? else {
                continue;
            };
            ensure!(
                m.env.sender == hub.identity()
                    && m.env.kind == "evt.coordinator.decision"
                    && m.env.v == 2
                    && m.env.about.as_ref().is_some_and(|a| {
                        a.repo.as_ref() == Some(&task.repo) && a.issue == Some(task.issue)
                    })
                    && m.body["rule"] == rule
                    && m.body["trigger"] == trigger,
                "decision id already used"
            );
            return Ok(true);
        }
        Ok(false)
    }

    /// Pick a worker for the task, if it is due one. Gives the tasks in hand,
    /// or None for an offer already decided on an earlier delivery.
    pub(super) async fn admit(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        (at, freed): (At, bool),
        previous_class: Option<Complexity>,
    ) -> Result<Option<usize>> {
        let trigger = at.seq;
        // Room offers, state wakes and cleared workers all use a scoped ID.
        // Pending steps go straight to finish.
        if freed
            && (journal.row.replaced.iter().any(|old| old.is(&at))
                || Self::offer_decided(hub, &journal.row.task, at).await?)
        {
            return Ok(None);
        }
        loop {
            let mut snapshot = journal.taken(hub).await?;
            let unread = journal.unread(&snapshot);
            let row = &mut *journal.row;
            row.deferred = None;
            row.wants_room = false;
            row.awaits = None;
            row.short = None;
            // Label edits can arrive in pieces while the queue still shows
            // ready. A held task keeps its last complete class and its slot.
            if row.work.control.is_some() || snapshot.staffed().contains(&row.task) {
                row.work.class = row.work.class.or(previous_class);
            } else if let Some(unread) = unread {
                // The event is folded all the same. The next try offers the room.
                row.wants_room = true;
                self.read_later(hub, &row.task, trigger, &unread).await?;
            } else if row.work.class.is_some() || trigger > row.work.labels_at {
                // A skipped relabel before a turn end can restore the class.
                let step = self.ready(hub, row, (at, freed), &mut snapshot).await?;
                if step.as_ref().is_some_and(|s| s.choice.is_ok()) && !journal.fresh() {
                    self.reading.end();
                    continue;
                }
                let row = &mut *journal.row;
                row.pending = step;
                row.wants_room |= row.pending.as_ref().is_some_and(|s| s.choice.is_err());
                if let Some(step) = &row.pending
                    && let Ok(pick) = &step.choice
                {
                    let (worker, binding) = (step.worker.clone(), pick.binding.clone());
                    journal.reserve(&worker, &binding)?;
                }
            }
            return Ok(Some(snapshot.in_hand().len()));
        }
    }
}
