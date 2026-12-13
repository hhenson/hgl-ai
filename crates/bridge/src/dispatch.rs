use super::*;

enum DeregisterOutcome {
    Done,
    Busy(watch::Receiver<u64>),
    Failed(String),
}

impl<B: BusApi> Bridge<B> {
    /// Open the inbox, then serve it until stopped between pulls.
    pub(super) async fn fetch_loop(
        self: Arc<Self>,
        seat: Arc<SeatRt>,
        tx: mpsc::Sender<Option<B::Delivery>>,
        sync: mpsc::UnboundedReceiver<()>,
        mut stopped: watch::Receiver<bool>,
    ) {
        let name = seat.name();
        let pause = Duration::from_secs(5);
        let mut inbox = loop {
            if *stopped.borrow() {
                return;
            }
            let opened = tokio::select! {
                result = self.bus.inbox(name) => result,
                _ = down(&mut stopped) => return,
            };
            match opened {
                Ok(i) => break i,
                Err(e) => {
                    tracing::warn!(target: "hgl_ai_bridge", seat = %name, "opening the inbox: {e}")
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(pause) => {},
                _ = down(&mut stopped) => return,
            }
        };
        if seat.cfg.headless {
            inbox.allow_unknown_kinds();
        }
        fetch_inbox(
            name.clone(),
            tx,
            sync,
            stopped,
            inbox,
            (self.opts.fetch_max, self.opts.fetch_wait),
            self.power_awake.subscribe(),
        )
        .await;
    }

    pub(super) async fn on_delivery(
        &self,
        seat: &Arc<SeatRt>,
        d: Arc<B::Delivery>,
        st: &mut SeatState<B::Delivery>,
        control: &SeatControl,
    ) {
        if *control.borrow() != RunState::Serving || *seat.lost.borrow() {
            st.pending.push(d);
            return;
        }
        let seq = d.seq();
        if st.failed_acks.contains_key(&seq) {
            if d.ack().await.is_ok() {
                st.failed_acks.remove(&seq);
                st.watch.confirmed(seq);
            }
            return;
        }
        // A handle buffered before this bridge's confirmed ack or term of the same note:
        // the note is done, and must not be held or run again (hgl-ai#731, #764).
        if let Some(is_term) = st.watch.was_settled(seq) {
            let _ = if is_term {
                d.term().await
            } else {
                d.ack().await
            };
            return;
        }
        // A redelivery of a note already held: keep the newest handle, run it once.
        if let Some(p) = st.pending.iter_mut().find(|p| p.seq() == seq) {
            *p = d;
            return;
        }
        if let Some(r) = st.releasing.iter_mut().find(|r| r.delivery.seq() == seq) {
            r.delivery = d;
            return;
        }
        if let Some(p) = st
            .failed_reports
            .iter_mut()
            .flat_map(|report| &mut report.deliveries)
            .find(|p| p.seq() == seq)
        {
            *p = d;
            return;
        }
        if let Some(p) = st.tick_batch.get_mut(&seq) {
            // A settling entry stays: its ack may have been taken even so.
            *p = d;
            return;
        }
        if let Some((p, _)) = st.deferred.iter_mut().find(|(p, _)| p.seq() == seq) {
            *p = d;
            return;
        }
        if let Some(r) = st.running.as_ref() {
            let mut ds = lock(&r.deliveries);
            if ds.iter().any(|x| x.seq() == seq) {
                ds.push(d);
                return;
            }
        }
        if !*self.power_awake.borrow() {
            st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            return;
        }
        // A clean turn can only retry persistence. A later durable end
        // supersedes it even if cleanup already removed the tree.
        if d.note().kind == Kind::Assign
            && let Some(task) = d.note().task()
            && st.finishing_assigns.get(&task) == Some(&seq)
        {
            let result = match self.bus.ended_get(seat.name(), &task).await {
                Ok(Some(end)) if end > seq => Ok(()),
                Ok(_) => {
                    self.roles
                        .mark_assign_done(self, seat.name(), &task, seq)
                        .await
                }
                Err(e) => Err(e.into()),
            };
            if let Err(e) = result {
                tracing::warn!(seat = %seat.name(), %task, seq, "repairing completed assign: {e}");
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            } else {
                st.finishing_assigns.remove(&task);
                self.release(seat, st, [crate::inbox_record::PendingRelease::ack(d)])
                    .await;
            }
            return;
        }
        // The watchdog record may list this delivery from an earlier pass: drop it there
        // before any path below acknowledges it (hgl-ai#731). Adopt the previous bridge's
        // durable release record first so any saved ack or terminate decision runs without
        // starting a turn again (hgl-ai#764).
        if seat.cfg.headless {
            if self.adopt_release_record(seat, st).await.is_err() {
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
            if let Some(decision) = st.release.state.decision_for(seq) {
                if self.adopt_watch_record(seat.name(), st).await.is_err() {
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                }
                st.watch.adopted_owed.remove(&seq);
                tracing::info!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    seq,
                    action = ?decision,
                    "carrying out saved release decision"
                );
                st.releasing
                    .push(crate::inbox_record::PendingRelease::saved(d, decision));
                self.flush_releasing(seat, st, crate::inbox_record::SETTLE_TRIES)
                    .await;
                return;
            }
            let removed = match self.adopt_watch_record(seat.name(), st).await {
                Ok(()) => {
                    st.watch.adopted_owed.remove(&seq);
                    !st.watch_lists(seq) || self.release_watch(seat, st).await
                }
                Err(_) => false,
            };
            if !removed {
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
        }
        // The dispatch hold (hgl-ai#1154): looked at once it clears, in order.
        if self.hold_back(seat, st, &d).await {
            return;
        }
        tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq, kind = %d.note().kind, from = %d.note().sender, "note");
        if d.note().kind == Kind::Answer
            && hgl_ai_proto::SoftLimitAnswer::is_envelope(&d.note().body)
        {
            let answer = hgl_ai_proto::SoftLimitAnswer::parse(&d.note().body).ok();
            self.answer_soft_limit(seat, d, st, answer).await;
            return;
        }
        if (d.note().kind.ends_task() || d.note().branch.is_some() || d.note().pr.is_some())
            && !self.cfg.controller().is_ok_and(|s| d.note().sender == s)
            && d.note().sender.as_str() != self.cfg.github.coord_seat
        {
            tracing::warn!(target: "hgl_ai_bridge", %seq, "task-ending or PR-scoped note from an unexpected seat; terminated");
            let _ = d.term().await;
            return;
        }
        if d.note().kind == Kind::Build {
            // Only builders take `build` jobs (docs/build.md BUILD-6, hgl-ai#15): no turn.
            self.refuse_build(seat.name(), &d).await;
            return;
        }
        let mut resolved_receipt = None;
        match self.bus.resolve_build_delivery(&d).await {
            Ok(crate::bus::BuildDelivery::Other) => {}
            Ok(crate::bus::BuildDelivery::Rejected(why)) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    seq,
                    subject = %d.subject(),
                    "terminating invalid protected build delivery: {why}"
                );
                let _ = d.term().await;
                return;
            }
            Ok(crate::bus::BuildDelivery::Resolved(resolved)) => {
                if let Some(key) = &resolved.dedup_key {
                    match self.is_duplicate_completion(seat, st, &d, key).await {
                        Ok(true) => {
                            tracing::info!(
                                target: "hgl_ai_bridge",
                                seat = %seat.name(),
                                seq,
                                build = %key.build_id,
                                delivery = key.delivery,
                                "duplicate build completion delivery; acked"
                            );
                            self.ack_direct(seat, st, &d).await;
                            return;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!(
                                target: "hgl_ai_bridge",
                                seat = %seat.name(),
                                seq,
                                "checking build completion deduplication: {e}; held, looked at again in {:?}",
                                self.opts.hub_retry
                            );
                            st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                            return;
                        }
                    }
                }
                resolved_receipt = Some(resolved);
            }
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    seq,
                    "resolving protected build delivery: {e}; held, looked at again in {:?}",
                    self.opts.hub_retry
                );
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
        }
        // Every note passes here before it can start a turn.
        let mut known_end = None;
        if let Some(task) = d.note().task() {
            match self.known_end(seat, &task, seq).await {
                Ok(Some(end)) if seq < end => {
                    // Sent before its task ended, delivered after (hgl-ai#2): moot.
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq, kind = %d.note().kind, %task, "a note of an ended task sent before its end; acked");
                    if d.note().kind == Kind::Assign {
                        let why = format!(
                            "seat {} already saw this task end at seq {end}",
                            seat.name()
                        );
                        self.drop_assign(seat, d, &task, &why, st).await;
                        return;
                    }
                    self.ack_direct(seat, st, &d).await;
                    return;
                }
                Ok(Some(end)) if seq == end && d.note().kind.ends_task() => {
                    // The end it made is recorded: a redelivery after a lost ack. Whatever
                    // runs in the task now is a restart, newer than this note.
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq, kind = %d.note().kind, %task, "an ending note whose end is recorded already; acked");
                    self.ack_direct(seat, st, &d).await;
                    return;
                }
                Ok(end) => {
                    known_end = end;
                }
                Err(e) => {
                    // Without the hub's answer the note may be moot: no turn; held, kept
                    // alive, and looked at again (no delivery spent, PROTO-8).
                    tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), seq, %task, "reading {}: {e}; held, looked at again in {:?}", hgl_ai_proto::KV_ENDED, self.opts.hub_retry);
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                }
            }
        }
        if d.note().kind.ends_task() {
            // An end note that was waiting for the hub must not interrupt a
            // turn once a handover has started.
            if *control.borrow() != RunState::Serving || *seat.lost.borrow() {
                st.pending.push(d);
                return;
            }
            self.end_task(seat, d, st, control).await;
        } else if d.note().kind == Kind::Assign
            && let Some(task) = d.note().task()
        {
            let effective_end = known_end.max(lock(&seat.ended).get(&task));
            match self
                .held_assign_reason(seat, &task, seq, effective_end, st)
                .await
            {
                Ok(Some(why)) => {
                    self.drop_assign(seat, d, &task, &why, st).await;
                }
                Ok(None) => {
                    if *control.borrow() != RunState::Serving || *seat.lost.borrow() {
                        st.pending.push(d);
                    } else if seat.cfg.headless && self.defer_delivery(st, &d).await {
                        st.tick_batch.insert(seq, d);
                    } else {
                        st.pending.push(d);
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), seq, %task, "checking assignment: {e}; held, looked at again in {:?}", self.opts.hub_retry);
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                }
            }
        } else if seat.cfg.headless && self.defer_delivery(st, &d).await {
            if let Some(resolved) = resolved_receipt {
                st.resolved_receipts.insert(seq, resolved);
            }
            st.tick_batch.insert(seq, d);
        } else {
            if let Some(resolved) = resolved_receipt {
                st.resolved_receipts.insert(seq, resolved);
            }
            st.pending.push(d);
        }
    }

    /// Apply a soft-limit answer only through the exact running turn it names. A marked
    /// answer is control traffic, valid or malformed, never a new turn: wrong senders,
    /// wrong turns and late or duplicate deliveries are acknowledged without queueing it.
    async fn answer_soft_limit(
        &self,
        seat: &Arc<SeatRt>,
        d: Arc<B::Delivery>,
        st: &mut SeatState<B::Delivery>,
        answer: Option<hgl_ai_proto::SoftLimitAnswer>,
    ) {
        let authenticated = self.cfg.controller().is_ok_and(|c| c == d.note().sender);
        let valid = answer.is_some();
        let running = answer.as_ref().and_then(|answer| {
            st.running
                .as_ref()
                .filter(|running| authenticated && running.turn_id == answer.turn)
        });
        if let (Some(running), Some(answer)) = (running, answer) {
            // The role checks the warning, its freshness, deadline and duplicates. A closed
            // receiver means the turn finished first and keeps its own outcome.
            let _ = running.soft_limit_replies.send(answer);
        } else {
            tracing::info!(
                target: "hgl_ai_bridge",
                seat = %seat.name(),
                seq = d.seq(),
                authenticated,
                valid,
                "soft-limit answer is invalid or does not name the authenticated controller's live turn; ignored"
            );
        }
        self.ack_direct(seat, st, &d).await;
    }

    /// Deduplicate direct builder delivery (`hgl.notes.builder.<seat>`) and coordinator
    /// recovery-reference delivery (`hgl.notes.build-recovery.<seat>`) for the same build
    /// completion, both in-memory and across bridge restarts via `inbox_settled_through`
    /// plus exact-subject retained lookup.
    async fn is_duplicate_completion(
        &self,
        seat: &SeatRt,
        st: &mut SeatState<B::Delivery>,
        d: &B::Delivery,
        key: &hgl_ai_proto::build::CompletionDedupKey,
    ) -> std::result::Result<bool, BusError> {
        if st.completed_completions.contains(key) {
            return Ok(true);
        }
        let seq = d.seq();
        let active_matches = |other_seq: u64| {
            other_seq != seq
                && st
                    .resolved_receipts
                    .get(&other_seq)
                    .and_then(|r| r.dedup_key.as_ref())
                    == Some(key)
        };
        if st.pending.iter().any(|p| active_matches(p.seq()))
            || st.tick_batch.keys().any(|s| active_matches(*s))
            || st
                .releasing
                .iter()
                .any(|r| active_matches(r.delivery.seq()))
            || st
                .running
                .as_ref()
                .is_some_and(|r| lock(&r.deliveries).iter().any(|x| active_matches(x.seq())))
        {
            return Ok(true);
        }
        if key.expired {
            return Ok(false);
        }
        let counterpart = if d.subject() == seat.name().builder_subject() {
            Some((
                seat.name().build_recovery_subject(),
                hgl_ai_proto::build::ReceiptGeneration::Recovery(key.delivery)
                    .message_id(seat.name()),
            ))
        } else if d.subject() == seat.name().build_recovery_subject() {
            Some((
                seat.name().builder_subject(),
                hgl_ai_proto::build::ReceiptGeneration::Delivery(key.delivery)
                    .message_id(seat.name()),
            ))
        } else {
            None
        };
        if let Some((subject, msg_id)) = counterpart
            && let Some(floor) = self.bus.inbox_settled_through(seat.name()).await?
            && floor > 0
            && let Some(prior_seq) = self
                .bus
                .retained_note_on(&subject, key.delivery, &msg_id)
                .await?
            && prior_seq < seq
            && prior_seq <= floor
        {
            st.record_completed_completion(key.clone());
            return Ok(true);
        }
        Ok(false)
    }

    /// Whether `seat` already holds `task` for another (or already completed) assignment
    /// (hgl-ai#467). Returns `Some(reason)` when the `assign` at `seq` is a duplicate to drop.
    async fn held_assign_reason(
        &self,
        seat: &SeatRt,
        task: &TaskKey,
        seq: u64,
        ended: Option<u64>,
        st: &SeatState<B::Delivery>,
    ) -> Result<Option<String>> {
        let live = |tree_seq: Option<u64>| ended.is_none_or(|e| tree_seq.is_some_and(|s| s > e));
        if let Some(held) = st.finishing_assigns.get(task)
            && live(Some(*held))
        {
            // A scoped landing may already have removed the old tree while
            // its completion receipt is still owed. Recheck newer intent
            // after repair, when the remaining trees can decide admission.
            if seq > *held {
                return Err(BridgeError::Invalid(format!(
                    "waiting for completion of assign seq {held}"
                )));
            }
            return Ok(Some(format!(
                "seat {} is completing assign seq {held}",
                seat.name()
            )));
        }
        if let Some(r) = st.running.as_ref()
            && r.target
                == (Target::Tree {
                    task: task.clone(),
                    review: false,
                })
            && live(r.start)
        {
            // The same assignment in a running turn was already coalesced.
            // A follow-up may still be registering a local-only completion.
            if r.start == Some(seq) {
                return Err(BridgeError::Invalid("assignment tree in use".into()));
            }
            return Ok(Some(format!(
                "seat {} is already running a turn for this task",
                seat.name()
            )));
        }
        if let Some(p) = st.pending.iter().find(|p| {
            p.note().kind == Kind::Assign
                && p.note().task().as_ref() == Some(task)
                && ended.is_none_or(|e| p.seq() > e)
        }) {
            return Ok(Some(format!(
                "seat {} already has queued assign seq {}",
                seat.name(),
                p.seq()
            )));
        }
        let recs = self.bus.trees().await?;
        let records = recs.iter().filter(|r| {
            r.seat == *seat.name()
                && r.task == *task
                && !r.review
                && live(r.handoff_seq.max(r.assign_seq).max(r.seq))
        });
        let shared = self.bus.assign_done_get(seat.name(), task).await?;
        // A task file that exists but cannot be read may need its own
        // marker repaired. Don't turn a failed read into a foreign replay.
        let file = self.roles.assignment_file(seat.name(), task)?;
        if shared == Some(seq) {
            // The former host completed the turn but may have handed the
            // seat over before registering it. Repair only a matching tree.
            for rec in records.clone().filter(|r| {
                r.host != self.cfg.host
                    && r.assign_done_seq < Some(seq)
                    && (r.seq == Some(seq)
                        || r.assign_seq == Some(seq)
                        || r.handoff_seq == Some(seq))
            }) {
                self.bus.repair_tree_assignment(rec, seq).await?;
            }
        }
        if let Some(file) = file.filter(|f| live(f.handoff_seq.max(f.assign_seq).max(f.seq))) {
            let local = file.assign_done_seq.is_some_and(|done| done >= seq);
            let registered = records.clone().any(|r| {
                r.host == self.cfg.host
                    && r.seq == file.seq
                    && r.created_at == file.created_at
                    && r.assign_done_seq >= Some(seq)
            });
            // A restart can find either half of the completion. An unfinished
            // local tree alone cannot authorize a rerun on this host (#1613).
            let completed =
                shared == Some(seq) || records.clone().any(|r| r.assign_done_seq >= Some(seq));
            if local
                || (completed
                    && (file.seq == Some(seq)
                        || file.assign_seq == Some(seq)
                        || file.handoff_seq == Some(seq)))
            {
                if !local || !registered {
                    self.roles
                        .mark_assign_done(
                            self,
                            seat.name(),
                            task,
                            file.assign_done_seq.unwrap_or(seq).max(seq),
                        )
                        .await?;
                }
                return Ok(Some(format!(
                    "seat {} already completed assign seq {}",
                    seat.name(),
                    seq
                )));
            }
            if file.seq != Some(seq)
                && file.assign_seq != Some(seq)
                && file.handoff_seq != Some(seq)
            {
                let held = file
                    .handoff_seq
                    .max(file.assign_seq)
                    .max(file.seq)
                    .map(|s| format!(" from seq {s}"))
                    .unwrap_or_default();
                return Ok(Some(format!(
                    "seat {} already holds a live tree for this task{held}",
                    seat.name()
                )));
            }
        }
        if shared >= Some(seq) {
            return Ok(Some(format!(
                "seat {} already completed assign seq {seq}",
                seat.name()
            )));
        }
        for rec in records {
            if rec.assign_done_seq.is_some_and(|done| done >= seq) {
                return Ok(Some(format!(
                    "seat {} already completed assign seq {} on {}",
                    seat.name(),
                    seq,
                    rec.host
                )));
            }
            if rec.seq != Some(seq) && rec.assign_seq != Some(seq) && rec.handoff_seq != Some(seq) {
                let held = rec
                    .handoff_seq
                    .max(rec.assign_seq)
                    .max(rec.seq)
                    .map(|s| format!(" from seq {s}"))
                    .unwrap_or_default();
                return Ok(Some(format!(
                    "seat {} already holds a live tree on {}{held}",
                    seat.name(),
                    rec.host
                )));
            }
        }
        Ok(None)
    }

    /// Drop a duplicate or stale `assign` without starting a turn, and report it once to
    /// the sender (hgl-ai#467).
    async fn drop_assign(
        &self,
        seat: &Arc<SeatRt>,
        d: Arc<B::Delivery>,
        task: &TaskKey,
        why: &str,
        st: &mut SeatState<B::Delivery>,
    ) {
        let seq = d.seq();
        tracing::info!(
            target: "hgl_ai_bridge",
            seat = %seat.name(),
            seq,
            %task,
            %why,
            "duplicate or stale assign; dropped"
        );
        if !lock(&seat.assign_drops).contains(seq) {
            let sender = &d.note().sender;
            let to = if sender.is_reserved() || hgl_ai_proto::build::is_build_address(sender) {
                match self.cfg.controller() {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            seq,
                            %task,
                            "reporting dropped assign: {e}"
                        );
                        self.ack_direct(seat, st, &d).await;
                        return;
                    }
                }
            } else {
                sender.clone()
            };
            let body = format!(
                "[bridge] {}/{}: dropped duplicate `assign` (seq {seq}) for {}#{}: {why}.",
                self.cfg.host,
                seat.name(),
                task.repo,
                task.issue
            );
            let mut reply = hgl_ai_proto::Note::new(seat.name().clone(), to, Kind::Note, body);
            reply.repo = Some(task.repo.clone());
            reply.issue = task.issue;
            let id = format!(
                "assign-drop/{}/{}/{}/{seq}",
                seat.name(),
                task.repo,
                task.issue
            );
            if let Err(e) = self.bus.send_with_id(&reply, &id).await {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    seq,
                    %task,
                    "reporting dropped assign to {}: {e}; held, looked at again in {:?}",
                    reply.recipient,
                    self.opts.hub_retry
                );
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
            lock(&seat.assign_drops).record(seq);
        }
        self.ack_direct(seat, st, &d).await;
    }

    /// The end of `task` for the seat that rules on its note at stream sequence `seq`: this
    /// host's cache of its own ends when that makes the note moot, else the hub's
    /// `HGL_ENDED`, the authority, so a seat moved from another host knows the ends seen there.
    async fn known_end(
        &self,
        seat: &SeatRt,
        task: &TaskKey,
        seq: u64,
    ) -> std::result::Result<Option<u64>, BusError> {
        let cached = lock(&seat.ended).get(task);
        if cached.is_some_and(|end| seq < end) {
            return Ok(cached);
        }
        self.bus.ended_get(seat.name(), task).await
    }

    /// `landed` / `closed` (PROTO-14): stop the task's turn, drop its queued notes, remove
    /// the seat's trees of it, record the end on the hub, send a cleanup receipt; no agent
    /// turn. The note is acked once the end is recorded, else held and done again later. A
    /// tree made for a note sent after this one (a restart of the task; this note redelivered
    /// before its end was recorded) is not this note's: it and its turn are left alone.
    async fn end_task(
        &self,
        seat: &Arc<SeatRt>,
        d: Arc<B::Delivery>,
        st: &mut SeatState<B::Delivery>,
        control: &SeatControl,
    ) {
        let note = d.note().clone();
        let Some(task) = note.task() else {
            tracing::warn!(
                target: "hgl_ai_bridge",
                seq = d.seq(),
                "a `{}` note without a task; acked",
                note.kind
            );
            self.ack_direct(seat, st, &d).await;
            return;
        };
        // A branch recorded in task.json is not enough: a turn may have checked out
        // another PR without updating that record yet.
        let mut matching = [note.kind != Kind::Landed; 2];
        if note.kind == Kind::Landed {
            for review in [false, true] {
                let Some(dir) = self.roles.task_dir(seat.name(), &task, review) else {
                    continue;
                };
                let Some(file) = self.roles.read_removal(&dir) else {
                    continue;
                };
                if review {
                    matching[1] = note.pr == Some(task.issue)
                        || note.head.is_some() && file.head.as_deref() == note.head.as_deref();
                } else if note.branch.is_some() && file.branch.as_deref() == note.branch.as_deref()
                {
                    match self.roles.checkout_matches(&dir, &file).await {
                        Ok(matches) => matching[0] = matches,
                        Err(()) => {
                            st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                            return;
                        }
                    }
                }
            }
        }
        // A cached end means a previous attempt began ending this task but might not
        // have recorded it on the hub. A later tree does not cancel that obligation.
        let retry = lock(&seat.ended).get(&task) == Some(d.seq());
        if !matching.iter().any(|m| *m) {
            if retry
                && self
                    .bus
                    .ended_put(seat.name(), &task, d.seq())
                    .await
                    .is_err()
            {
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
            self.ack_direct(seat, st, &d).await;
            return;
        }
        let mut protected = [false, true].into_iter().any(|review| {
            !matching[review as usize]
                && self
                    .roles
                    .task_dir(seat.name(), &task, review)
                    .is_some_and(|dir| dir.exists())
        });
        let end = d.seq();
        let ends = |start: Option<u64>| start.is_none_or(|s| s < end);
        let mut stopped = false;
        let mut kept = None;
        if let Some(r) = st.running.as_mut()
            && r.target.task() == Some(&task)
            && match &r.target {
                Target::Tree { review, .. } => matching[*review as usize],
                _ => false,
            }
        {
            if ends(r.start) {
                let _ = r.stop.send(Stop::Now);
                let out = (&mut r.handle).await;
                let r = st.running.take().expect("checked");
                self.finish(seat, r, out, st, Some(end), control).await;
                stopped = true;
            } else {
                kept = Some(r.target.clone());
            }
        }
        // A running turn could have switched branches while it was stopping.
        if stopped && note.kind == Kind::Landed && matching[0] {
            let dir = self.roles.task_dir(seat.name(), &task, false);
            if let Some((dir, file)) =
                dir.and_then(|dir| self.roles.read_removal(&dir).map(|file| (dir, file)))
            {
                if file.branch.as_deref() != note.branch.as_deref() {
                    matching[0] = false;
                    protected = true;
                } else {
                    match self.roles.checkout_matches(&dir, &file).await {
                        Ok(true) => {}
                        Ok(false) => {
                            matching[0] = false;
                            protected = true;
                        }
                        Err(()) => {
                            st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                            return;
                        }
                    }
                }
            } else {
                matching[0] = false;
                protected = true;
            }
        }
        if !matching.iter().any(|m| *m) {
            if retry
                && self
                    .bus
                    .ended_put(seat.name(), &task, d.seq())
                    .await
                    .is_err()
            {
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
            self.ack_direct(seat, st, &d).await;
            return;
        }
        if !protected {
            let cached = lock(&seat.ended).end(task.clone(), end);
            if cached.is_err() {
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
        }
        // Notes of the task still queued (the seat was busy elsewhere) would recreate its
        // tree and run a turn after the removal: they are moot. Notes sent after this one
        // (a later seq) are newer intent and stay.
        let (moot, rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut st.pending).into_iter().partition(|p| {
                !protected && p.seq() < d.seq() && p.note().task().as_ref() == Some(&task)
            });
        st.pending = rest;
        for p in &moot {
            tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq = p.seq(), kind = %p.note().kind, %task, "a queued note of an ended task; acked");
        }
        // Acked once the release decision is persisted and the watchdog record drops them;
        // until then no turn can start them.
        self.release(
            seat,
            st,
            moot.into_iter()
                .map(crate::inbox_record::PendingRelease::ack),
        )
        .await;
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        let mut deferred_deregister = Vec::new();
        let mut cleared = Vec::new();
        let mut cleanup_unsaved: Option<String> = None;
        for review in [false, true] {
            if !matching[review as usize] {
                continue;
            }
            let target = Target::Tree {
                task: task.clone(),
                review,
            };
            if kept.as_ref() == Some(&target) {
                tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq = end, %target, "the running turn is of a restart after this end; left alone");
                continue;
            }
            if self.tree_reused_by_queued_note(seat, st, &task, review, end) {
                tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq = end, %target, "a queued note reuses the tree after this end; left alone");
                retire_cleanup_owed(seat, st, &task, review, Instant::now());
                continue;
            }
            if let Some(dir) = self
                .roles
                .task_dir(seat.name(), &task, review)
                .filter(|p| p.exists())
            {
                let start = self
                    .roles
                    .read_removal(&dir)
                    .and_then(|f| f.effective_seq());
                if !ends(start) {
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq = end, ?start, %target, "a tree made after this end; left alone");
                    continue;
                }
                // A process that still holds the turn lock is a stray of an earlier turn.
                let lp = dir.join(lock::TURN_LOCK);
                if lp.exists()
                    && matches!(FileLock::turn_patiently(&lp).await, Ok(None))
                    && !lock::reap_lock_holders(&lp, self.opts.kill_grace).await
                {
                    errors.push(format!("a process still held {}", lp.display()));
                }
            }
            let expected = if note.kind == Kind::Landed {
                self.roles
                    .task_dir(seat.name(), &task, review)
                    .and_then(|dir| self.roles.read_removal(&dir))
                    .and_then(|file| if review { file.head } else { file.branch })
            } else {
                None
            };
            enum RemoveStep {
                Removed,
                Absent,
                Failed(String),
            }
            let step = match self.stage_deregister(seat, &task, review, end) {
                Ok(staged) => {
                    let (s, t) = (seat.name().clone(), task.clone());
                    match self.roles.remove(s, t, review).await {
                        Ok(Ok(Some(rm))) => {
                            if let Some(msg) = self
                                .deregister_removed(seat, st, &task, review, end, &rm)
                                .await
                            {
                                deferred_deregister.push(msg);
                            }
                            removed.push(rm);
                            RemoveStep::Removed
                        }
                        Ok(Ok(None)) => {
                            if let Some((key, record, newly_staged)) = staged
                                && let Some(msg) = self
                                    .deregister_staged_absent(
                                        seat,
                                        st,
                                        &task,
                                        review,
                                        end,
                                        &key,
                                        record.as_ref(),
                                        newly_staged,
                                    )
                                    .await
                            {
                                deferred_deregister.push(msg);
                            }
                            RemoveStep::Absent
                        }
                        Ok(Err(e)) => {
                            if let Some((key, record, true)) = staged {
                                lock(&seat.deregister).unstage(&key, record.as_ref(), end);
                            }
                            RemoveStep::Failed(e.to_string())
                        }
                        Err(e) => {
                            if let Some((key, record, true)) = staged {
                                lock(&seat.deregister).unstage(&key, record.as_ref(), end);
                            }
                            RemoveStep::Failed(format!("removal panicked: {e}"))
                        }
                    }
                }
                Err(e) => RemoveStep::Failed(format!("saving deregistration intent: {e}")),
            };
            match step {
                // Owed apart from the end, which stands: tried again until it works.
                RemoveStep::Failed(e) => {
                    if let Err(save_err) = lock(&seat.cleanup).try_owe_scoped(
                        &task,
                        review,
                        end,
                        &e,
                        expected.as_deref(),
                    ) {
                        cleanup_unsaved = Some(format!("saving local cleanup debt: {save_err}"));
                    }
                    let at = Instant::now() + self.opts.cleanup_retry;
                    st.cleanup_due = Some(st.cleanup_due.map_or(at, |cur| cur.min(at)));
                    errors.push(format!(
                        "{e} (the removal is tried again every {:?} until it works)",
                        self.opts.cleanup_retry
                    ));
                }
                RemoveStep::Removed => {
                    lock(&seat.cleanup).settle(&task, review);
                    if lock(&seat.cleanup).is_empty() {
                        st.cleanup_due = None;
                    }
                    rearm_suspended_deregisters(seat, st, &task, review, Instant::now());
                    if !review {
                        self.retire_assignment(seat, st, &task, end).await;
                    }
                }
                RemoveStep::Absent => {
                    lock(&seat.cleanup).settle(&task, review);
                    if lock(&seat.cleanup).is_empty() {
                        st.cleanup_due = None;
                    }
                    rearm_suspended_deregisters(seat, st, &task, review, Instant::now());
                    if !review {
                        self.retire_assignment(seat, st, &task, end).await;
                    }
                }
            }
            cleared.push(target);
        }
        st.busy.retain(|t, _| !cleared.contains(t));
        st.prep_failures.retain(|t, _| !cleared.contains(t));
        lock(&seat.busy_told).retain(|t| !cleared.contains(t));
        lock(&seat.prep_told).retain(|t| !cleared.contains(t));
        lock(&seat.blocked_told).retain(|t| !cleared.contains(t));
        if let Some(why) = cleanup_unsaved {
            tracing::warn!(
                target: "hgl_ai_bridge",
                seat = %seat.name(),
                %task,
                "{why}; holding end delivery for retry"
            );
            if st.cleanup_failure_told.insert(d.seq())
                && (!removed.is_empty()
                    || stopped
                    || !errors.is_empty()
                    || !deferred_deregister.is_empty())
            {
                let body = service::cleanup_body(
                    &self.cfg.host,
                    seat.name(),
                    &note,
                    &task,
                    &removed,
                    stopped,
                    &errors,
                    &deferred_deregister,
                    self.roles.work_root(),
                );
                self.tell(seat.name(), Kind::Done, Some(&task), body).await;
            }
            st.deferred
                .push((d, Instant::now() + self.deregister_retry_delay()));
            return;
        }
        st.cleanup_failure_told.remove(&d.seq());
        let recorded = if protected && !retry {
            Ok(())
        } else {
            self.bus.ended_put(seat.name(), &task, d.seq()).await
        };
        if !removed.is_empty() || stopped || !errors.is_empty() || !deferred_deregister.is_empty() {
            let body = service::cleanup_body(
                &self.cfg.host,
                seat.name(),
                &note,
                &task,
                &removed,
                stopped,
                &errors,
                &deferred_deregister,
                self.roles.work_root(),
            );
            self.tell(seat.name(), Kind::Done, Some(&task), body).await;
        }
        match recorded {
            Ok(()) => {
                self.ack_direct(seat, st, &d).await;
            }
            Err(e) => {
                // Done again later, the note finds nothing left to remove and records the end.
                tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), %task, "recording the end in {}: {e}; held, done again in {:?}", hgl_ai_proto::KV_ENDED, self.opts.hub_retry);
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            }
        }
    }

    /// A branch-scoped landing can remove the assignment's tree while a
    /// review tree survives. No task-wide end will retire this repair.
    async fn retire_assignment(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        task: &TaskKey,
        end: u64,
    ) {
        let Some(&seq) = st.finishing_assigns.get(task) else {
            return;
        };
        if seq >= end
            || self
                .bus
                .assign_done_put(seat.name(), task, seq)
                .await
                .is_err()
        {
            return;
        }
        st.finishing_assigns.remove(task);
        if let Some(i) = st.deferred.iter().position(|(d, _)| d.seq() == seq) {
            let (d, _) = st.deferred.remove(i);
            self.release(seat, st, [crate::inbox_record::PendingRelease::ack(d)])
                .await;
        }
    }

    fn deregister_retry_delay(&self) -> Duration {
        self.opts.hub_retry.min(self.opts.cleanup_retry)
    }

    /// Persist a directory's generation before `remove()` deletes it, so a stop between
    /// local deletion and registry deregistration never loses the intent.
    fn stage_deregister(
        &self,
        seat: &SeatRt,
        task: &TaskKey,
        review: bool,
        end: u64,
    ) -> std::io::Result<Option<(String, Option<hgl_ai_proto::TreeRecord>, bool)>> {
        let Some(dir) = self
            .roles
            .task_dir(seat.name(), task, review)
            .filter(|p| p.exists())
        else {
            return Ok(None);
        };
        let key = hgl_ai_proto::tree_key(&self.cfg.host, seat.name(), task, review);
        let record = self
            .roles
            .read_removal(&dir)
            .filter(|f| {
                (f.seat.as_str(), &f.task(), f.review) == (seat.name().as_str(), task, review)
            })
            .map(|f| self.roles.tree_record(&dir, &f))
            .filter(|r| r.key() == key);
        let newly_staged =
            lock(&seat.deregister).stage(task, review, end, key.clone(), record.clone())?;
        Ok(Some((key, record, newly_staged)))
    }

    /// Try to deregister a locally removed tree under the in-process registry mutex,
    /// without blocking the seat loop if the mutex is held. Preserves the generation check
    /// so a newer tree made at the same key is never deleted.
    async fn try_deregister(
        &self,
        key: &str,
        record: Option<&hgl_ai_proto::TreeRecord>,
        end: u64,
    ) -> DeregisterOutcome {
        let _reg = match self.try_registry_lock_or_watch(key) {
            service::RegistryTry::Acquired(g) => g,
            service::RegistryTry::Busy(rx) => return DeregisterOutcome::Busy(rx),
        };
        let result = match record.filter(|r| r.key() == key) {
            Some(rec) => self.bus.tree_del_of(rec).await,
            None => match self.bus.tree_record(key).await {
                Ok(Some(rec))
                    if rec.key() == key
                        && rec
                            .handoff_seq
                            .max(rec.assign_seq)
                            .max(rec.seq)
                            .is_none_or(|s| s <= end) =>
                {
                    self.bus.tree_del_of(&rec).await
                }
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            },
        };
        match result {
            Ok(()) => DeregisterOutcome::Done,
            Err(e) => {
                tracing::warn!(target: "hgl_ai_bridge", %key, "deregistering: {e}");
                DeregisterOutcome::Failed(e.to_string())
            }
        }
    }

    async fn settle_or_defer_deregister(
        &self,
        seat: &SeatRt,
        st: &mut SeatState<B::Delivery>,
        entry: &cleanup::DeregisterOwed,
    ) -> Option<String> {
        let id = entry.generation_key();
        let delay = self.deregister_retry_delay();
        match self
            .try_deregister(&entry.key, entry.record.as_ref(), entry.end)
            .await
        {
            DeregisterOutcome::Done => {
                st.clear_deregister(&id);
                lock(&seat.deregister).settle(entry);
                None
            }
            DeregisterOutcome::Busy(rx) => {
                st.deregister_wait.insert(entry.key.clone(), rx);
                st.deregister_contended.insert(id.clone());
                st.deregister_due
                    .insert(id, Instant::now() + self.opts.cleanup_retry);
                lock(&seat.deregister).defer(entry, "registry lock busy");
                tracing::info!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    repo = %entry.repo,
                    issue = entry.issue,
                    key = %entry.key,
                    "registry lock busy; keeping deregistration owed"
                );
                Some(format!(
                    "{}: registry lock busy; deregistration retried when the lock releases (fallback timer {:?})",
                    entry.key, self.opts.cleanup_retry
                ))
            }
            DeregisterOutcome::Failed(why) => {
                st.clear_deregister(&id);
                st.deregister_due.insert(id, Instant::now() + delay);
                lock(&seat.deregister).defer(entry, &why);
                Some(format!(
                    "{}: {why}; deregistration retried every {delay:?}",
                    entry.key
                ))
            }
        }
    }

    async fn deregister_removed(
        &self,
        seat: &SeatRt,
        st: &mut SeatState<B::Delivery>,
        task: &TaskKey,
        review: bool,
        end: u64,
        rm: &hgl_ai_proto::task_tree::Removed,
    ) -> Option<String> {
        let record = rm.record.clone().filter(|r| r.key() == rm.key);
        let entry = cleanup::DeregisterOwed {
            repo: task.repo.clone(),
            issue: task.issue,
            review,
            end,
            key: rm.key.clone(),
            record,
            deferred: false,
            error: None,
            tries: 0,
        };
        let entry = lock(&seat.deregister).record_after_remove(entry);
        self.settle_or_defer_deregister(seat, st, &entry).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn deregister_staged_absent(
        &self,
        seat: &SeatRt,
        st: &mut SeatState<B::Delivery>,
        task: &TaskKey,
        review: bool,
        end: u64,
        key: &str,
        record: Option<&hgl_ai_proto::TreeRecord>,
        newly_staged: bool,
    ) -> Option<String> {
        if !newly_staged {
            return None;
        }
        let still_exists = self
            .roles
            .task_dir(seat.name(), task, review)
            .is_some_and(|p| p.exists());
        if still_exists || record.is_none() {
            lock(&seat.deregister).unstage(key, record, end);
            return None;
        }
        let entry = cleanup::DeregisterOwed {
            repo: task.repo.clone(),
            issue: task.issue,
            review,
            end,
            key: key.to_string(),
            record: record.cloned(),
            deferred: false,
            error: None,
            tries: 0,
        };
        self.settle_or_defer_deregister(seat, st, &entry).await
    }

    pub(crate) fn deregister_dir_matches(
        &self,
        seat: &hgl_ai_proto::Seat,
        d: &cleanup::DeregisterOwed,
    ) -> bool {
        let task = d.task();
        self.roles
            .task_dir(seat, &task, d.review)
            .filter(|p| p.exists())
            .is_some_and(|dir| match (&d.record, self.roles.read_removal(&dir)) {
                (Some(rec), Some(f)) => {
                    (f.seat.as_str(), &f.task(), f.review) == (seat.as_str(), &task, d.review)
                        && (&f.created_at, f.seq) == (&rec.created_at, rec.seq)
                }
                (None, Some(f)) => {
                    (f.seat.as_str(), &f.task(), f.review) != (seat.as_str(), &task, d.review)
                        || f.effective_seq().is_none_or(|s| s <= d.end)
                }
                (None, None) => true,
                (Some(_), None) => false,
            })
    }

    fn tree_reused_by_queued_note(
        &self,
        seat: &SeatRt,
        st: &SeatState<B::Delivery>,
        task: &TaskKey,
        review: bool,
        end: u64,
    ) -> bool {
        st.pending
            .iter()
            .chain(st.deferred.iter().map(|(d, _)| d))
            .chain(st.tick_batch.values())
            .any(|d| {
                d.note().task().as_ref() == Some(task)
                    && d.seq() > end
                    && match self.plan(seat, d.note()) {
                        turn::Plan {
                            target: Target::Tree { review: r, .. },
                            create,
                        } if r == review => {
                            create.is_none()
                                || self.roles.existing(seat.name(), task, review).is_some()
                        }
                        _ => false,
                    }
            })
    }

    /// Try again the deferred deregistrations and failed local removals the seat owes.
    pub(super) async fn retry_cleanup(&self, seat: &Arc<SeatRt>, st: &mut SeatState<B::Delivery>) {
        let now = Instant::now();
        let owed_dereg = lock(&seat.deregister).list();
        for d in owed_dereg {
            let id = d.generation_key();
            if st.deregister_due.get(&id).is_some_and(|at| *at > now) {
                continue;
            }
            let task = d.task();
            if self.deregister_dir_matches(seat.name(), &d) {
                let removal_owed = lock(&seat.cleanup)
                    .list()
                    .iter()
                    .any(|o| o.task() == task && o.review == d.review);
                st.clear_deregister(&id);
                if !removal_owed {
                    lock(&seat.deregister).settle(&d);
                }
                continue;
            }
            if self
                .settle_or_defer_deregister(seat, st, &d)
                .await
                .is_none()
            {
                if !d.review {
                    self.retire_assignment(seat, st, &task, d.end).await;
                }
                tracing::info!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    %task,
                    key = %d.key,
                    "settled deregistration after deferred cleanup"
                );
                if d.deferred {
                    let why = d.error.as_deref().unwrap_or("deferred");
                    let body = format!(
                        "[bridge] {}/{}: Cleanup: {}#{}: settled deregistration of removed generation for {} at try {} (had been deferred: {why}).",
                        self.cfg.host,
                        seat.name(),
                        task.repo,
                        task.issue,
                        d.key,
                        d.tries + 1,
                    );
                    self.tell(seat.name(), Kind::Done, Some(&task), body).await;
                }
            }
        }
        if !st.cleanup_due.is_some_and(|at| at <= now) {
            return;
        }
        let owed = lock(&seat.cleanup).list();
        for o in owed {
            let task = o.task();
            let target = Target::Tree {
                task: task.clone(),
                review: o.review,
            };
            if st.running.as_ref().is_some_and(|r| r.target == target) {
                continue;
            }
            // A newer note of the task, delivered but not run yet (held for the hub, a
            // busy target, a quota hold, a tick): its turn uses the retained tree, or its
            // create finishes the partial one. This older removal retires (hgl-ai#872).
            if self.tree_reused_by_queued_note(seat, st, &task, o.review, o.end) {
                retire_cleanup_owed(seat, st, &task, o.review, now);
                continue;
            }
            if let Some(dir) = self
                .roles
                .task_dir(seat.name(), &task, o.review)
                .filter(|p| p.exists())
            {
                let file = self.roles.read_removal(&dir);
                let changed = o.expected.as_deref().is_some_and(|expected| {
                    file.as_ref().is_none_or(|f| {
                        if o.review {
                            f.head.as_deref() != Some(expected)
                        } else {
                            f.branch.as_deref() != Some(expected)
                        }
                    })
                });
                if changed
                    || file
                        .as_ref()
                        .is_some_and(|f| f.effective_seq().is_some_and(|seq| seq > o.end))
                {
                    retire_cleanup_owed(seat, st, &task, o.review, now);
                    continue;
                }
                if o.expected.is_some()
                    && !o.review
                    && let Some(file) = file.as_ref()
                {
                    match self.roles.checkout_matches(&dir, file).await {
                        Ok(true) => {}
                        Ok(false) => {
                            retire_cleanup_owed(seat, st, &task, o.review, now);
                            continue;
                        }
                        Err(()) => continue,
                    }
                }
                let lp = dir.join(lock::TURN_LOCK);
                if lp.exists()
                    && matches!(FileLock::turn_patiently(&lp).await, Ok(None))
                    && !lock::reap_lock_holders(&lp, self.opts.kill_grace).await
                {
                    lock(&seat.cleanup).owe(
                        &task,
                        o.review,
                        o.end,
                        "a process still holds its turn lock",
                    );
                    continue;
                }
            }
            let staged = match self.stage_deregister(seat, &task, o.review, o.end) {
                Ok(staged) => staged,
                Err(e) => {
                    tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), %task, "the owed removal could not persist deregistration intent: {e}");
                    lock(&seat.cleanup).owe(
                        &task,
                        o.review,
                        o.end,
                        &format!("saving deregistration intent: {e}"),
                    );
                    continue;
                }
            };
            let (s, t, review) = (seat.name().clone(), task.clone(), o.review);
            match self.roles.remove(s, t, review).await {
                Ok(Ok(rm)) => {
                    lock(&seat.cleanup).settle(&task, o.review);
                    let deferred = match &rm {
                        Some(rm) => {
                            self.deregister_removed(seat, st, &task, o.review, o.end, rm)
                                .await
                        }
                        None => match staged {
                            Some((key, record, newly_staged)) => {
                                self.deregister_staged_absent(
                                    seat,
                                    st,
                                    &task,
                                    o.review,
                                    o.end,
                                    &key,
                                    record.as_ref(),
                                    newly_staged,
                                )
                                .await
                            }
                            None => None,
                        },
                    };
                    if !o.review {
                        self.retire_assignment(seat, st, &task, o.end).await;
                    }
                    let what = match &rm {
                        Some(rm) => {
                            let salvage = rm
                                .salvage
                                .as_ref()
                                .and_then(|p| p.strip_prefix(self.roles.work_root()).ok())
                                .map(|p| format!("; salvage: {}", p.display()))
                                .unwrap_or_default();
                            let deferred = deferred
                                .map(|msg| format!("; registry deregistration deferred ({msg})"))
                                .unwrap_or_default();
                            format!(
                                "removed {} at try {}, freed {}{salvage}{deferred}",
                                self.roles.task_dir_name(&task, o.review),
                                o.tries + 1,
                                hgl_ai_proto::render::human_bytes(rm.freed_bytes)
                            )
                        }
                        None => "nothing was left to remove".to_string(),
                    };
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), %task, "{what}");
                    let body = format!(
                        "[bridge] {}/{}: Cleanup: {}#{}: {what} (the removal at its end had failed: {}).",
                        self.cfg.host,
                        seat.name(),
                        task.repo,
                        task.issue,
                        o.error
                    );
                    self.tell(seat.name(), Kind::Done, Some(&task), body).await;
                }
                Ok(Err(e)) => {
                    if let Some((key, record, true)) = staged {
                        lock(&seat.deregister).unstage(&key, record.as_ref(), o.end);
                    }
                    tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), %task, "the owed removal failed again: {e}");
                    lock(&seat.cleanup).owe(&task, o.review, o.end, &e.to_string());
                }
                Err(e) => {
                    if let Some((key, record, true)) = staged {
                        lock(&seat.deregister).unstage(&key, record.as_ref(), o.end);
                    }
                    lock(&seat.cleanup).owe(
                        &task,
                        o.review,
                        o.end,
                        &format!("removal panicked: {e}"),
                    );
                }
            }
        }
        st.cleanup_due = if lock(&seat.cleanup).is_empty() {
            None
        } else {
            Some(Instant::now() + self.opts.cleanup_retry)
        };
    }

    /// `runtime family/model`.
    pub(super) fn describe(&self, b: &Binding) -> String {
        match self.cfg.resolve(b) {
            Ok(r) => {
                let runtime = r
                    .profile
                    .as_ref()
                    .map_or_else(|| r.runtime.to_string(), |p| format!("{}@{p}", r.runtime));
                format!("{} {}/{}", runtime, r.family, r.model)
            }
            Err(e) => format!("{} ({e})", b.runtime),
        }
    }

    /// Terminate a `build` note sent to an agent seat and tell its sender.
    async fn refuse_build(&self, seat: &Seat, d: &B::Delivery) {
        let n = d.note();
        tracing::warn!(target: "hgl_ai_bridge", %seat, seq = d.seq(), from = %n.sender, "a build job at an agent seat; terminated");
        if let Err(e) = d.term().await {
            tracing::warn!(target: "hgl_ai_bridge", %seat, seq = d.seq(), "terminating: {e}");
        }
        let body = format!(
            "[bridge] Not a builder: {seat} is an agent seat, so your `build` note (seq {}) was dropped. Builders take jobs at `builder-<label>`; use `hgl-ai build run --platform P` (`hgl-ai builder list`).",
            d.seq()
        );
        let mut r = hgl_ai_proto::Note::new(seat.clone(), n.sender.clone(), Kind::Note, body);
        r.repo = n.repo.clone();
        r.issue = n.issue;
        if let Err(e) = self.bus.send(&r).await {
            tracing::warn!(target: "hgl_ai_bridge", %seat, "telling {}: {e}", n.sender);
        }
    }

    /// Send a note to the controller (`[github] controller`); failures are logged.
    /// Send a note to the controller; whether the hub took it.
    pub async fn tell(
        &self,
        from: &Seat,
        kind: Kind,
        task: Option<&TaskKey>,
        body: String,
    ) -> bool {
        let to = match self.cfg.controller() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(target: "hgl_ai_bridge", kind = %kind, "not sent: {e}");
                return false;
            }
        };
        let mut n = hgl_ai_proto::Note::new(from.clone(), to, kind, body);
        if let Some(t) = task {
            n.repo = Some(t.repo.clone());
            n.issue = t.issue;
        }
        match self.bus.send(&n).await {
            Ok(()) => {
                if let Some(event) = hgl_ai_proto::Event::for_note(&n) {
                    self.bus.publish_event_best_effort(event).await;
                }
                true
            }
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    kind = %kind, "sending to {}: {e}", n.recipient
                );
                false
            }
        }
    }
}

/// Re-arm any suspended deregistration entries for `(task, review)` once local removal settles.
fn rearm_suspended_deregisters<D>(
    seat: &SeatRt,
    st: &mut SeatState<D>,
    task: &TaskKey,
    review: bool,
    now: Instant,
) {
    for d in lock(&seat.deregister).list() {
        if d.task() == *task && d.review == review {
            st.deregister_due.entry(d.generation_key()).or_insert(now);
        }
    }
}

/// Settle a retired local removal and re-arm any suspended deregistration entry for that tree
/// so the retry loop can settle or finish deregistering it once local removal no longer owns it.
fn retire_cleanup_owed<D>(
    seat: &SeatRt,
    st: &mut SeatState<D>,
    task: &TaskKey,
    review: bool,
    now: Instant,
) {
    lock(&seat.cleanup).settle(task, review);
    if lock(&seat.cleanup).is_empty() {
        st.cleanup_due = None;
    }
    rearm_suspended_deregisters(seat, st, task, review, now);
}
