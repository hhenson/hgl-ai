use crate::inbox_record::PendingRelease;
use crate::seats::usage::FallbackAccounts;
use crate::turn::{Ending, Failure};
use crate::*;

// Planning and draining must agree on which notes can share a checkout.
fn work_stream(target: &Target, created: i128) -> Option<i128> {
    matches!(target, Target::Tree { review: false, .. }).then_some(created)
}

impl<B: BusApi> Bridge<B> {
    pub(super) async fn finish_handoff(
        &self,
        seat: &Seat,
        task: &TaskKey,
        d: &B::Delivery,
    ) -> Result<()> {
        if d.note().kind == Kind::Sendback {
            // Its checkout already records the handoff. Only Assign needs
            // the local replay barrier and registry repair (#1613).
            self.bus.assign_done_put(seat, task, d.stamp()).await?;
            Ok(())
        } else {
            self.roles
                .mark_assign_done(self, seat, task, d.stamp())
                .await
        }
    }

    /// A retired handoff may only start from an existing reservation.
    async fn retain_reserved_handoffs(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) -> bool {
        if self.roles.reserves_work_slot(seat.config())
            && let Some(bus) = self.bus.jetstream_hub()
        {
            // Validate before planning so a retired creator cannot supply
            // a checkout to another delivery. A read error leaves it held.
            let handoffs = st
                .pending
                .iter()
                .filter(|d| matches!(d.note().kind, Kind::Assign | Kind::Sendback))
                .filter_map(|d| Some((d.note().task()?, d.stamp())))
                .collect::<Vec<_>>();
            if handoffs.is_empty() {
                return !st.pending.is_empty();
            }
            let checked = Box::pin(async {
                let token = self.confirm_seat_lease(seat).await?;
                let retired = bus.reserve_handoffs(seat.name(), &token, handoffs).await?;
                self.confirm_seat_lease(seat).await?;
                Ok::<_, BusError>(retired)
            })
            .await;
            match checked {
                Ok(retired) => {
                    for (task, stamp) in retired {
                        tracing::warn!(seat = %seat.name(), %task, seq = stamp.seq, "retired handoff has no capacity reservation");
                        st.pending.retain(|d| d.stamp() != stamp);
                    }
                }
                Err(e) => {
                    tracing::warn!(seat = %seat.name(), "checking handoff reservations: {e}");
                    st.busy.insert(
                        self.plan(seat, st.pending[0].note()).target,
                        Instant::now() + self.opts.hub_retry,
                    );
                    return false;
                }
            }
        }
        !st.pending.is_empty()
    }

    /// Start the next turn from `pending`: the first group of notes sharing a target that
    /// is not busy. A note of a task whose tree a queued `assign` or `review` makes joins
    /// that tree's turn. While the gate is closed (ROLE-18, ROLE-19) a note that would make
    /// a new tree stays held in `pending`, kept alive, until it opens: an `assign` under
    /// `drain` or low disk, any new tree (a review, a moved task's tree) under low disk.
    /// Nothing starts during a quota hold, or while the dispatch hold covers the seat
    /// (hgl-ai#1154), read again right before a turn starts.
    pub(crate) async fn start_next(
        self: &Arc<Self>,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        control: &SeatControl,
    ) -> Option<Running<B::Delivery>> {
        if st.pending.is_empty() {
            return None;
        }
        let now = Instant::now();
        self.back_to_primary(seat).await;
        if lock(&seat.quota_until).is_some_and(|t| t > now) {
            return None;
        }
        // Held: read again only once stale.
        if (st.hold.held() && self.hold_check(seat, st, false).await)
            || !self.retain_reserved_handoffs(seat, st).await
        {
            return None;
        }
        let mut review_stream = None;
        if st.pending.iter().any(|d| d.note().review.is_some())
            && let Some(bus) = self.bus.jetstream_hub()
        {
            let generation = match bus.notes_tail().await {
                Ok((stream, _)) => stream.parse::<i64>().ok(),
                Err(e) => {
                    tracing::warn!(%e, "cannot bind review deliveries to Notes");
                    None
                }
            };
            st.pending.retain(|d| {
                d.note().review.is_none()
                    || !obsolete_review(d.published_at().timestamp_nanos_opt(), generation)
            });
            if st.pending.is_empty() {
                return None;
            }
            review_stream = Some(generation);
        }
        let mut plans: Vec<turn::Plan> = st
            .pending
            .iter()
            .map(|d| self.plan(seat, d.note()))
            .collect();
        // A note for no tree yet, of a task whose tree a queued note makes: into that turn.
        let makers: Vec<_> = plans
            .iter()
            .zip(&st.pending)
            .filter(|(p, _)| p.create.is_some())
            .map(|(p, d)| {
                (
                    p.target.clone(),
                    work_stream(&p.target, d.stamp().stream_created),
                )
            })
            .collect();
        let mut awaiting_tree = HashSet::new();
        for (i, (d, p)) in st.pending.iter().zip(plans.iter_mut()).enumerate() {
            if p.target == Target::Inbox
                && let Some(t) = d.note().task()
            {
                let mut creators = makers
                    .iter()
                    .filter(|(target, _)| target.task() == Some(&t))
                    .peekable();
                if creators.peek().is_some() {
                    if let Some((target, _)) = creators
                        .find(|(_, stream)| stream.is_none_or(|s| s == d.stamp().stream_created))
                    {
                        p.target = target.clone();
                    } else {
                        // Replan after the other stream's creator has run.
                        awaiting_tree.insert(i);
                    }
                }
            }
        }
        let mut gate = None;
        let mut held = Vec::with_capacity(plans.len());
        for (i, (d, p)) in st.pending.iter().zip(&plans).enumerate() {
            let new_tree = match &p.target {
                Target::Tree { task, review } => {
                    p.create.is_some()
                        && (*review || self.roles.existing(seat.name(), task, *review).is_none())
                }
                Target::Inbox => false,
            };
            let gated = if new_tree {
                let g = match gate {
                    Some(g) => g,
                    None => *gate.insert(self.gate_check().await),
                };
                (d.note().kind == Kind::Assign && g != Gate::Open) || g == Gate::LowDisk
            } else {
                false
            };
            // A follow-up would publish the tree again and could overwrite
            // a registry-only completion before its local repair.
            held.push(
                gated
                    || awaiting_tree.contains(&i)
                    || matches!(&p.target, Target::Tree { task, review: false }
                if st.finishing_assigns.iter().any(|(t, _)| t == task)),
            );
        }
        // A note that joins a held maker's tree is held with it.
        let held_targets: HashSet<_> = plans
            .iter()
            .zip(&held)
            .zip(&st.pending)
            .filter(|((p, h), _)| **h && p.create.is_some())
            .map(|((p, _), d)| (&p.target, work_stream(&p.target, d.stamp().stream_created)))
            .collect();
        for ((p, h), d) in plans.iter().zip(held.iter_mut()).zip(&st.pending) {
            if !*h
                && p.create.is_none()
                && held_targets
                    .contains(&(&p.target, work_stream(&p.target, d.stamp().stream_created)))
            {
                *h = true;
            }
        }
        // Stamp each checkout before grouping, including secondary members.
        if let Some(generation) = review_stream {
            for ((plan, d), hold) in plans.iter_mut().zip(&st.pending).zip(&mut held) {
                if let Some(Create::Review {
                    stamp: Some(stamp), ..
                }) = &mut plan.create
                {
                    stamp.stream = generation
                        .zip(d.published_at().timestamp_nanos_opt())
                        .map(|(created, _)| created.to_string());
                    *hold |= stamp.stream.is_none();
                }
            }
        }
        // A review set's notes start one turn (hgl-ai#1769): while some have not come, the
        // ones here wait, up to `set_gather` from when the set was first seen.
        let sets = review_sets(&st.pending, &held);
        st.set_gather.retain(|key, _| sets.contains_key(key));
        for (key, (listed, present)) in &sets {
            // A member whose tree another process holds keeps the whole set waiting, so no
            // other member's target starts it early.
            if let Some(until) = present
                .iter()
                .filter_map(|j| st.busy.get(&plans[*j].target).copied())
                .filter(|until| *until > now)
                .max()
            {
                for j in present {
                    st.busy.insert(plans[*j].target.clone(), until);
                }
            }
            let have: HashSet<u64> = present
                .iter()
                .map(|j| st.pending[*j].note().issue)
                .collect();
            if listed.iter().all(|pr| have.contains(pr)) {
                // Complete: whatever held its notes for it lets them go.
                if let Some(until) = st.set_gather.remove(key) {
                    for j in present {
                        if st.busy.get(&plans[*j].target) == Some(&until) {
                            st.busy.remove(&plans[*j].target);
                        }
                    }
                }
                continue;
            }
            let until = *st
                .set_gather
                .entry(key.clone())
                .or_insert(now + self.opts.set_gather);
            if until > now {
                for j in present {
                    let busy = st.busy.entry(plans[*j].target.clone()).or_insert(until);
                    *busy = (*busy).max(until);
                }
            }
        }
        // Review trees may belong to a prior host of this seat. The hub registry
        // supplies their identity without relying on that host's filesystem.
        let review_trees = if st.pending.iter().any(|d| d.note().kind == Kind::Review) {
            self.bus.trees().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let controller = self.cfg.controller().expect("validated controller");
        let triage_seats: HashSet<Seat> = if st.pending.iter().any(|d| {
            d.note().priority == hgl_ai_proto::NotePriority::High && d.note().kind == Kind::Assign
        }) {
            self.roles.priority_senders(self).await
        } else {
            HashSet::new()
        };
        // Rank whole eligible turns: sendbacks and reviews of an existing review tree
        // precede new work, then high priority precedes normal. Ties keep stream order.
        let mut best: Option<(usize, bool, bool, u64)> = None;
        for i in 0..plans.len() {
            if held[i] || st.busy.get(&plans[i].target).is_some_and(|u| *u > now) {
                continue;
            }
            let mut followup = false;
            let mut high = false;
            let mut first = u64::MAX;
            for j in 0..plans.len() {
                if held[j]
                    || plans[j].target != plans[i].target
                    || work_stream(&plans[i].target, st.pending[i].stamp().stream_created)
                        != work_stream(&plans[j].target, st.pending[j].stamp().stream_created)
                {
                    continue;
                }
                let note = st.pending[j].note();
                first = first.min(st.pending[j].seq());
                followup |= note.kind == Kind::Sendback
                    || (note.kind == Kind::Review
                        && note.task().is_some_and(|task| {
                            review_trees
                                .iter()
                                .any(|r| r.seat == *seat.name() && r.task == task && r.review)
                                || self.roles.existing(seat.name(), &task, true).is_some()
                        }));
                high |=
                    self.roles
                        .accepts_high_priority(note, &controller, &triage_seats, seat.name());
            }
            if best.is_none_or(|(_, f, h, seq)| {
                (followup, high) > (f, h) || ((followup, high) == (f, h) && first < seq)
            }) {
                best = Some((i, followup, high, first));
            }
        }
        let idx = best?.0;
        let mut target = plans[idx].target.clone();
        // A set's turn runs in the tree of its first listed member here; the others' notes
        // join it, each making its own review tree beside it.
        let set = (0..plans.len())
            .filter(|j| !held[*j] && plans[*j].target == target)
            .find_map(|j| review_set(st.pending[j].note()).map(|(key, _)| key));
        // An end can remove a tree after this group was queued, then
        // defer before recording its result. Reconcile every takeover
        // before settle can retire the only durable evidence.
        let targets = set
            .as_ref()
            .map_or(std::slice::from_ref(&idx), |key| sets[key].1.as_slice());
        for &j in targets {
            if let Target::Tree { task, .. } = &plans[j].target
                && let Err(error) = self.recover_missing(seat, st, task).await
            {
                tracing::warn!(seat = %seat.name(), %task, "recovering cleanup before takeover: {error}");
                st.busy.insert(
                    plans[j].target.clone(),
                    Instant::now() + self.opts.hub_retry,
                );
                return None;
            }
        }
        if self.hold_check(seat, st, true).await {
            return None;
        }
        let hold = self.bus.state_get("hold").await.ok().flatten();
        let mode = self.bus.state_get("mode").await.ok().flatten();
        // The signal writer and this dispatch commit share the watch lock. A
        // handover during the lookups above leaves the entire group queued.
        if self.cfg.power.can_sleep
            && !self
                .power_event(hgl_ai_bus::power::PowerEvent::Heartbeat)
                .await
                .is_ok_and(|p| p.awake())
        {
            return None;
        }
        let state = control.borrow();
        let lost = seat.lost.borrow();
        if *state != RunState::Serving || *lost {
            return None;
        }
        let members: Vec<usize> = match &set {
            Some(key) => {
                let (listed, present) = &sets[key];
                let mut present = present.clone();
                present.sort_by_key(|j| {
                    let pr = st.pending[*j].note().issue;
                    (
                        listed.iter().position(|l| *l == pr).unwrap_or(usize::MAX),
                        st.pending[*j].stamp(),
                    )
                });
                if let Some(first) = present.first() {
                    target = plans[*first].target.clone();
                }
                st.set_gather.remove(key);
                present
            }
            None => Vec::new(),
        };
        // The first listed review member owns the primary tree, even when
        // another member was delivered first in a different stream.
        let primary = members.first().copied().unwrap_or(idx);
        let stream = st.pending[primary].stamp().stream_created;
        let mut group = Vec::new();
        let mut creates = Vec::new();
        let mut set_trees: Vec<(hgl_ai_bus::DeliveryStamp, TaskKey, Create)> = Vec::new();
        let mut set_targets = Vec::new();
        let mut rest = Vec::new();
        for (j, ((d, p), h)) in st.pending.drain(..).zip(plans).zip(held).enumerate() {
            if work_stream(&target, d.stamp().stream_created) != work_stream(&target, stream) {
                rest.push(d);
            } else if p.target == target && !h {
                creates.push((d.stamp(), p.create));
                group.push(d);
            } else if members.contains(&j)
                && let (Target::Tree { task, .. }, Some(create)) = (&p.target, p.create)
            {
                if let Some(index) = set_targets.iter().position(|t| *t == p.target) {
                    if d.stamp() > set_trees[index].0 {
                        set_trees[index] = (d.stamp(), task.clone(), create);
                    }
                } else {
                    set_trees.push((d.stamp(), task.clone(), create));
                    set_targets.push(p.target.clone());
                }
                group.push(d);
            } else {
                rest.push(d);
            }
        }
        st.pending = rest;
        // A deferred or redelivered note may have arrived after a newer one.
        group.sort_by_key(|d| d.stamp());
        if let Target::Tree { task, review } = &target {
            // A turn of the task after its end is a restart: the tree is its now, not a
            // removal still owed (older notes of the task are moot, so these are later).
            lock(&seat.cleanup).settle(task, *review);
        }
        for t in &set_targets {
            if let Target::Tree { task, review } = t {
                lock(&seat.cleanup).settle(task, *review);
            }
        }
        let create = self.roles.choose_create(creates);
        // A plain follow-up may lead the group. Only the selected creator
        // identifies the generation of the checkout and its running turn.
        let creator = create.as_ref().map(|(stamp, _)| *stamp);
        let stream = creator.map_or(stream, |stamp| stamp.stream_created);
        let notes_stream = (stream > 0).then_some(stream);
        // A Sendback can reuse a checkout without a creation plan. Protect
        // that handoff even while the turn is still writing the task file.
        let handoff = group
            .iter()
            .filter(|d| matches!(d.note().kind, Kind::Assign | Kind::Sendback))
            .map(|d| d.stamp())
            .max();
        let group_assign = group
            .iter()
            .filter(|d| d.note().kind == Kind::Assign)
            .map(|d| d.seq())
            .max();
        // The tree the turn runs in: one kept from before (a review always gets a new one),
        // or the one its creating note makes.
        let (start, assign) = match &target {
            Target::Inbox => (None, None),
            Target::Tree { task, review } => {
                let fresh = matches!(create, Some((_, Create::Review { .. })));
                match self.roles.existing(seat.name(), task, *review) {
                    Some(dir) if !fresh => {
                        let file = self.roles.read_task(&dir);
                        let start = file
                            .as_ref()
                            .and_then(|f| hgl_ai_bus::DeliveryStamp::checkout(f, stream))
                            .max(creator)
                            .max(handoff);
                        let file_assign = file
                            .as_ref()
                            .and_then(|f| f.unfinished_assign(notes_stream));
                        (start, file_assign.max(group_assign))
                    }
                    _ => (
                        creator.max(handoff),
                        (!*review).then_some(group_assign).flatten(),
                    ),
                }
            }
        };
        let (binding_idx, _) = seat.current();
        let tick = group
            .iter()
            .filter(|d| {
                seat.cfg.headless
                    && d.note().kind == Kind::Tick
                    && d.note().sender == Seat::console()
                    && st.release.state.notes_stream == Some(d.stamp().stream_created)
            })
            .map(|d| d.stamp())
            .max();
        let held = tick.into_iter().flat_map(|tick| {
            st.tick_batch
                .range(..tick.seq)
                .filter(move |(_, d)| d.stamp().stream_created == tick.stream_created)
        });
        let tick_batch: Vec<_> = held.clone().map(|(_, d)| d.stamp()).collect();
        let tick_notes: Vec<_> = held
            .map(|(_, d)| (d.seq(), d.delivered(), d.note().clone()))
            .collect();
        let notes = group
            .iter()
            .map(|d| (d.seq(), d.delivered(), d.note().clone()))
            .collect();
        // A single inbox turn may contain two streams with the same sequence.
        // Keep the exact delivery attached to its position in the prompt.
        let resolved_receipts = group
            .iter()
            .map(|d| d.stamp())
            .chain(tick_batch.iter().copied())
            .enumerate()
            .filter_map(|(index, stamp)| {
                st.resolved_receipts
                    .get(&stamp)
                    .map(|r| (index, (stamp, r.summary.clone())))
            })
            .collect();
        let (stop_tx, stop_rx) = watch::channel(Stop::None);
        let (soft_limit_tx, soft_limit_rx) = mpsc::unbounded_channel();
        let turn_id = self.next_turn_id(seat.name());
        let slot = TreeSlot::default();
        // Preserve the delivered header across note expiry. A broker sequence
        // alone cannot distinguish a start from a competing assignment.
        let sequence_start = group.iter().rev().find_map(|delivery| {
            let id = delivery.msg_id()?;
            (id.starts_with("sequence-start/")
                && id.len() <= 256
                && matches!(delivery.note().kind, Kind::Assign | Kind::Note)
                && delivery.note().recipient == *seat.name()
                && delivery.note().task().as_ref() == target.task())
            .then(|| {
                Box::new(hgl_ai_proto::SequenceAdmission {
                    seq: delivery.seq(),
                    message_id: id.into(),
                    ordinal: 0, // Assigned when the turn updates its tree.
                })
            })
        });
        let job = turn::Job {
            notes_stream,
            seat: seat.clone(),
            turn_id: turn_id.clone(),
            target: target.clone(),
            create,
            set_trees,
            notes,
            sequence_start,
            tick_notes,
            resolved_receipts,
            hold,
            mode,
            binding_idx,
            stop: stop_rx,
            stop_control: stop_tx.clone(),
            soft_limit_replies: Some(soft_limit_rx),
            slot: slot.clone(),
        };
        let host = self.clone();
        let handle = tokio::spawn(async move { host.roles.turn(&host, job).await });
        drop(lost);
        drop(state);
        Some(Running {
            signalled: Default::default(),
            tick_batch,
            turn_id,
            target,
            start,
            assign: assign.map(|seq| hgl_ai_bus::DeliveryStamp {
                stream_created: stream,
                seq,
            }),
            deliveries: Arc::new(Mutex::new(group)),
            stop: stop_tx,
            soft_limit_replies: soft_limit_tx,
            handle,
            slot,
        })
    }

    /// Settle the notes of an ended turn by its outcome. `end` is the delivery stamp of
    /// the ending note that stopped it, if one did. A real failure is counted and naked (or
    /// dead-lettered); an administrative hold keeps the notes in `pending`, alive, and spends
    /// no delivery (PROTO-8).
    pub(crate) async fn finish(
        &self,
        seat: &Arc<SeatRt>,
        r: Running<B::Delivery>,
        out: std::result::Result<TurnOut, JoinError>,
        st: &mut SeatState<B::Delivery>,
        end: Option<hgl_ai_bus::DeliveryStamp>,
        control: &SeatControl,
    ) {
        let ds: Vec<Arc<B::Delivery>> = lock(&r.deliveries).clone();
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                // The turn task panicked or was cancelled: kill its tree, then count it.
                let tree = lock(&r.slot).clone();
                if let Some(t) = tree {
                    proc::reap(&t, self.opts.kill_grace, Duration::from_secs(10)).await;
                }
                tracing::error!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(), "turn task failed: {e}"
                );
                let why = format!("the turn task failed: {e}");
                if self.hold_returned(seat, st, &ds, &why).await {
                    return;
                }
                let failure = Failure {
                    why,
                    ending: Ending::Crashed { exit: None },
                    cause: None,
                    progress: "the turn task ended without its own record".into(),
                    note: ds
                        .iter()
                        .min_by_key(|d| d.seq())
                        .map(|d| (d.seq(), d.note().kind, d.note().sender.clone())),
                    task: r.target.task().cloned(),
                    turn_id: String::new(),
                };
                return self.failed(seat, st, &ds, failure).await;
            }
        };
        let seqs: Vec<u64> = ds.iter().map(|d| d.seq()).collect();
        tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), ?seqs, target = %r.target, outcome = ?out.outcome, "turn ended");
        if !matches!(out.outcome, Outcome::Busy(_)) {
            lock(&seat.busy_told).remove(&r.target);
        }
        if !matches!(out.outcome, Outcome::PrepFailed(_) | Outcome::Blocked(_)) {
            st.prep_failures.remove(&r.target);
        }
        // `Busy` comes before the refresh, so it says nothing of whether the tree healed:
        // the notice already delivered stands (hgl-ai#89).
        if !matches!(
            out.outcome,
            Outcome::PrepFailed(_) | Outcome::Blocked(_) | Outcome::Busy(_)
        ) {
            lock(&seat.prep_told).remove(&r.target);
            lock(&seat.blocked_told).remove(&r.target);
        }
        // When an ending note stopped this turn, notes sent before the end are moot
        // regardless of how the turn exited (e.g. non-zero exit on SIGTERM).
        let ds = if let Some(e) = end
            && !matches!(out.outcome, Outcome::Clean | Outcome::Stopped)
        {
            let mut keep = Vec::new();
            let mut moot = Vec::new();
            for d in ds {
                if d.stamp() < e {
                    moot.push(PendingRelease::ack(d));
                } else {
                    keep.push(d);
                }
            }
            // Acked once the watchdog record drops them, retiring their adopted dates.
            self.release(seat, st, moot).await;
            if keep.is_empty() {
                return;
            }
            keep
        } else {
            ds
        };
        match out.outcome {
            Outcome::Clean => {
                seat.exhausted_told.store(false, Ordering::Relaxed);
                let mut ds = ds;
                // A cumulative review has no PR whose Landed could retire its
                // checkout. Retire only its own generation after a clean turn.
                if end.is_none()
                    && let Target::Tree { task, review: true } = &r.target
                    && let Some(d) = ds
                        .iter()
                        .filter(|d| {
                            let n = d.note();
                            n.is_wide_review()
                                && n.sender.as_str() == self.cfg.github.coord_seat
                                && n.task().as_ref() == Some(task)
                        })
                        .max_by_key(|d| d.stamp())
                {
                    let seq = d.seq();
                    let recorded = match &out.audit_tree {
                        Some(tree) if tree.task == *task => {
                            self.finish_audit_cleanup(seat, tree, seq).await
                        }
                        _ => {
                            tracing::warn!(%task, "completed audit has no matching registration");
                            false
                        }
                    };
                    if !recorded {
                        st.deferred
                            .push((d.clone(), Instant::now() + self.opts.hub_retry));
                        let stamp = d.stamp();
                        ds.retain(|item| item.stamp() != stamp);
                    }
                }
                if end.is_none()
                    && let Target::Tree {
                        task,
                        review: false,
                    } = &r.target
                {
                    for d in newest(ds.clone()).into_iter().filter(|d| {
                        matches!(d.note().kind, Kind::Assign | Kind::Sendback)
                            && d.note().task().as_ref() == Some(task)
                            && d.note().recipient == *seat.name()
                    }) {
                        if let Err(e) = self.finish_handoff(seat.name(), task, &d).await {
                            tracing::warn!(seat = %seat.name(), %task, seq = d.seq(), "recording completed handoff: {e}; held for repair");
                            ds.retain(|item| !item.same_delivery(&d));
                            st.finishing_assigns.insert((task.clone(), d.stamp()));
                            st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                        }
                    }
                }
                // Complete the batch before acknowledging the tick. A crash or a
                // lost ack leaves the remaining originals and their tick replayable.
                let complete = self.settle_tick_batch(seat, st, &r.tick_batch, &ds).await;
                if complete {
                    for stamp in &r.tick_batch {
                        if let Some(resolved) = st.resolved_receipts.remove(stamp)
                            && let Some(key) = resolved.dedup_key
                        {
                            st.record_completed_completion(key);
                        }
                    }
                }
                // The turn's notes have left the loop's state: acked once the record
                // drops them.
                let mut done = Vec::new();
                for d in &ds {
                    if seat.cfg.headless
                        && st.release.state.notes_stream != Some(d.stamp().stream_created)
                    {
                        st.resolved_receipts.remove(&d.stamp());
                        continue;
                    }
                    if !complete && d.note().kind == Kind::Tick {
                        let _ = d.nak(self.opts.nak_delay).await;
                    } else {
                        if let Some(resolved) = st.resolved_receipts.remove(&d.stamp())
                            && let Some(key) = resolved.dedup_key
                        {
                            st.record_completed_completion(key);
                        }
                        done.push(PendingRelease::ack(d.clone()));
                    }
                }
                self.release(seat, st, done).await;
            }
            Outcome::Stopped => {
                // Its task ended (`landed`, `closed`): the notes sent before the end are moot;
                // later ones are newer intent and run again.
                let mut moot = Vec::new();
                for d in ds {
                    if end.is_none_or(|e| d.stamp() < e) {
                        st.resolved_receipts.remove(&d.stamp());
                        moot.push(PendingRelease::ack(d));
                    } else {
                        let _ = d.nak(self.opts.nak_delay).await;
                    }
                }
                self.release(seat, st, moot).await;
            }
            Outcome::Quota(msg) => {
                // Held, not naked: a quota refusal is no failure of the notes.
                let retiring = *control.borrow() != RunState::Serving;
                if !retiring
                    && !self
                        .failover(seat, out.binding_idx, &msg, &r.target, control)
                        .await
                {
                    *lock(&seat.quota_until) = Some(Instant::now() + self.opts.quota_retry);
                }
                st.pending.splice(0..0, newest(ds));
            }
            Outcome::PrepFailed(ref msg) | Outcome::Blocked(ref msg) => {
                // It may heal (the network, the hub, a fetch, a push resolving a stale tree):
                // held and tried again, backing off.
                let n = st.prep_failures.entry(r.target.clone()).or_insert(0);
                *n += 1;
                let wait = self.opts.prep_retry * (1u32 << (*n - 1).min(4));
                st.busy.insert(r.target.clone(), Instant::now() + wait);
                st.pending.splice(0..0, newest(ds));
                let told = match out.outcome {
                    Outcome::Blocked(_) => &seat.blocked_told,
                    _ => &seat.prep_told,
                };
                // Marked told only once the hub has the notice: a failed send is tried
                // again on the next preparation (hgl-ai#89).
                if !lock(told).contains(&r.target) {
                    let (kind, what) = match out.outcome {
                        Outcome::Blocked(_) => (
                            Kind::Blocked,
                            "fleet-health fault: a turn would run on a stale tree",
                        ),
                        _ => (Kind::Note, "could not prepare"),
                    };
                    let body = format!(
                        "[bridge] {}/{}: {what} {} for a turn: {msg}. Its notes are held and tried again (backing off to {:?}); a `closed` note for the task drops them.",
                        self.cfg.host,
                        seat.name(),
                        r.target,
                        self.opts.prep_retry * 16
                    );
                    if self.tell(seat.name(), kind, r.target.task(), body).await {
                        lock(told).insert(r.target.clone());
                    }
                }
            }
            Outcome::CannotStart(msg) => {
                // A retry fails alike: on headless seats, cap each cannot-start group to
                // `MAX_CANNOT_START_GROUP` deliveries so even huge batches always fit
                // inside the first release index chunk. Ordinary seats have no durable
                // release index and keep one cannot-start notice per failed turn.
                // A queued turn can span a Notes replacement. Once grouped,
                // even a discarded handle would leave its bare sequence in
                // the shared notice ID and durable TERM wait set.
                let mut ds = ds;
                if seat.cfg.headless {
                    ds.retain(|d| {
                        if st.release.state.notes_stream == Some(d.stamp().stream_created) {
                            return true;
                        }
                        st.resolved_receipts.remove(&d.stamp());
                        false
                    });
                }
                let releases = cannot_start_releases(
                    &self.cfg.host,
                    seat.name(),
                    &r.target,
                    &msg,
                    newest(ds),
                    seat.cfg.headless.then_some(MAX_CANNOT_START_GROUP),
                );
                self.release(seat, st, releases).await;
            }
            // A turn killed or failing under the dispatch hold spends no delivery: its
            // notes wait for the clear (hgl-ai#1154).
            Outcome::Failed(failure) => {
                if !self.hold_returned(seat, st, &ds, &failure.why).await {
                    self.failed(seat, st, &ds, *failure).await;
                }
            }
            Outcome::Shutdown => {
                for d in &ds {
                    st.resolved_receipts.remove(&d.stamp());
                }
                nak_all(&ds, self.opts.nak_delay).await;
            }
            Outcome::Busy(who) => {
                // Another process holds the task's turn lock: wait, do not start a second turn.
                st.busy
                    .insert(r.target.clone(), Instant::now() + self.opts.busy_retry);
                st.pending.splice(0..0, newest(ds));
                if lock(&seat.busy_told).insert(r.target.clone()) {
                    let body = format!(
                        "[bridge] {}/{}: another process ({who}) still holds the turn lock of {}; its notes wait.",
                        self.cfg.host,
                        seat.name(),
                        r.target
                    );
                    self.tell(seat.name(), Kind::Note, r.target.task(), body)
                        .await;
                }
            }
        }
    }

    /// A failed run (hgl-ai#1023): publish its `failed` event at once, then either retry
    /// it by the written rule for its passing cause or release its notes. Nothing outside
    /// the rule table is retried.
    async fn failed(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        ds: &[Arc<B::Delivery>],
        failure: Failure,
    ) {
        let note_seq = failure
            .note
            .as_ref()
            .map(|(seq, _, _)| *seq)
            .or_else(|| ds.iter().map(|d| d.seq()).min())
            .unwrap_or_default();
        // The rule's count bounds the retries through the hub's own delivery count: a
        // delivery that used its last attempt is not retried, across a restart too.
        let rule = failure
            .cause
            .and_then(|cause| self.opts.retry.iter().find(|r| r.cause == cause));
        let attempt = u32::try_from(ds.iter().map(|d| d.delivered()).max().unwrap_or(1))
            .unwrap_or(u32::MAX)
            .max(1);
        let retry = rule
            .filter(|rule| attempt <= rule.count)
            .map(|rule| (rule, attempt));
        let event = crate::failure::failed_event(seat.name(), &failure, note_seq, retry);
        match retry {
            Some((rule, _)) => {
                // A retried attempt publishes its event best-effort: the note is not
                // settled, and the next attempt reports again if this one is lost.
                if let Err(e) = self.bus.publish_event(&event).await {
                    tracing::warn!(
                        target: "hgl_ai_bridge",
                        seat = %seat.name(), seq = note_seq, "publishing the retry's failed event: {e}"
                    );
                }
                for d in newest(ds.to_vec()) {
                    st.resolved_receipts.remove(&d.stamp());
                    if let Err(e) = d.nak(rule.wait()).await {
                        tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), seq = d.seq(), "holding the note for its retry: {e}");
                    }
                }
            }
            None => {
                // The controller answers a failed run with a new note. Publish first:
                // the notes stay unacknowledged until the hub confirms the event, so a
                // transient hub error cannot settle them without the notification
                // (hgl-ai#1023, r14 P1). A restart redelivers them and the rerun
                // republishes the same final event id, deduplicated by the hub.
                match self.bus.publish_event(&event).await {
                    Ok(()) => {
                        self.release_failed(seat, st, newest(ds.to_vec())).await;
                    }
                    Err(e) => {
                        tracing::error!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(), seq = note_seq,
                            "publishing the failed event: {e}; its notes stay held until the hub confirms it"
                        );
                        st.failed_reports.push(FailedReport {
                            event,
                            deliveries: newest(ds.to_vec()),
                            retry_at: Instant::now() + self.opts.hub_retry,
                        });
                    }
                }
            }
        }
    }

    /// Headless seats already persist release decisions. On ordinary seats
    /// retry only the ACK on redelivery, even if its first reply was lost.
    async fn release_failed(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        deliveries: Vec<Arc<B::Delivery>>,
    ) {
        if seat.cfg.headless {
            self.release(seat, st, deliveries.into_iter().map(PendingRelease::ack))
                .await;
            return;
        }
        let now = Instant::now();
        st.failed_acks.retain(|_, until| *until > now);
        for d in deliveries {
            st.resolved_receipts.remove(&d.stamp());
            if *seat.lost.borrow() {
                break;
            }
            if d.ack().await.is_ok() {
                // The inbox can already contain later deliveries of this note.
                st.watch.confirmed(d.stamp());
            } else {
                st.failed_acks
                    .insert(d.stamp(), now + hgl_ai_bus::NOTES_MAX_AGE);
            }
        }
    }

    /// Retry the failed events whose hub publish did not confirm. On confirmation, the
    /// holdings' notes are released; on failure the publish is tried again after
    /// `hub_retry`. The same event id is reused, so a duplicate is dropped by the hub.
    pub(crate) async fn flush_failed_reports(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if st.failed_reports.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut keep = Vec::new();
        let mut releases = Vec::new();
        for mut report in std::mem::take(&mut st.failed_reports) {
            if report.retry_at > now {
                keep.push(report);
                continue;
            }
            match self.bus.publish_event(&report.event).await {
                Ok(()) => {
                    releases.extend(report.deliveries);
                }
                Err(e) => {
                    tracing::warn!(
                        target: "hgl_ai_bridge",
                        seat = %seat.name(), event = %report.event.id,
                        "the failed event is still unpublished: {e}; trying again in {:?}",
                        self.opts.hub_retry
                    );
                    report.retry_at = now + self.opts.hub_retry;
                    keep.push(report);
                }
            }
        }
        st.failed_reports = keep;
        if !releases.is_empty() {
            self.release_failed(seat, st, releases).await;
        }
    }

    /// The seat's binding after the cool-down: back to its primary (PROTO-17).
    async fn back_to_primary(&self, seat: &Arc<SeatRt>) {
        let since = *lock(&seat.failed_over_at);
        let Some(since) = since else { return };
        if since.elapsed() < self.opts.failover_cooldown {
            return;
        }
        let from = {
            let mut b = lock(&seat.binding);
            *lock(&seat.failed_over_at) = None;
            if *b == 0 {
                return;
            }
            std::mem::replace(&mut *b, 0)
        };
        *lock(&seat.quota_until) = None;
        seat.exhausted_told.store(false, Ordering::Relaxed);
        let from = self.describe(&seat.binding_at(from));
        let to = self.describe(&seat.binding_at(0));
        tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), %from, %to, "cool-down over; back to the primary binding");
        let body = format!(
            "[bridge] Seat {} on {} returns from {from} to its primary {to} after the {:?} cool-down.",
            seat.name(),
            self.cfg.host,
            self.opts.failover_cooldown
        );
        self.tell(seat.name(), Kind::Note, None, body).await;
    }

    /// PROTO-17: move the seat to its next binding after a quota refusal on `used`, skipping
    /// one whose family would break ROLE-11 for the refused turn's task. Whether it moved
    /// (or another refusal moved it already).
    async fn failover(
        &self,
        seat: &Arc<SeatRt>,
        used: usize,
        msg: &str,
        target: &Target,
        control: &SeatControl,
    ) -> bool {
        let cur = self
            .cfg
            .resolve(&seat.binding_at(used))
            .ok()
            .map(|r| r.family);
        let current_binding = seat.binding_at(used);
        let accounts = FallbackAccounts::new(
            &self.cfg,
            &self.opts.usage_sources,
            &current_binding,
            seat.cfg.fallback.iter().skip(used),
        )
        .await;
        let mut skipped = Vec::new();
        let mut to = None;
        for i in used + 1..=seat.cfg.fallback.len() {
            let b = seat.binding_at(i);
            let family = match self.cfg.resolve(&b) {
                Ok(r) => r.family,
                Err(e) => {
                    skipped.push(format!("{} ({e})", b.runtime));
                    continue;
                }
            };
            if let Some(why) = accounts.rejection(&b).await {
                skipped.push(format!("{} ({why})", self.describe(&b)));
                continue;
            }
            match self
                .roles
                .role9_block(&self.bus, seat.name(), target, cur, family)
                .await
            {
                None => {
                    to = Some(i);
                    break;
                }
                Some(why) => skipped.push(format!("{} ({why})", self.describe(&b))),
            }
        }
        {
            let state = control.borrow();
            if *state != RunState::Serving {
                return true;
            }
            let mut b = lock(&seat.binding);
            if *b != used {
                return true;
            }
            if let Some(i) = to {
                *b = i;
                *lock(&seat.failed_over_at) = Some(Instant::now());
            }
        }
        let from = self.describe(&seat.binding_at(used));
        let msg: String = msg.chars().take(200).collect();
        let skipped = if skipped.is_empty() {
            String::new()
        } else {
            format!(" Skipped: {}.", skipped.join("; "))
        };
        match to {
            Some(i) => {
                let to = self.describe(&seat.binding_at(i));
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(), %from, %to, "quota refusal; failing over"
                );
                let body = format!(
                    "[bridge] Failover: seat {} on {} moved from {from} to {to} after a quota refusal ({msg}). Later turns use {to}, and the seat returns to its primary after {:?}; ROLE-11 applies to the new family.{skipped}",
                    seat.name(),
                    self.cfg.host,
                    self.opts.failover_cooldown
                );
                self.tell(seat.name(), Kind::Note, None, body).await;
                true
            }
            None => {
                if !seat.exhausted_told.swap(true, Ordering::Relaxed) {
                    let body = format!(
                        "[bridge] Quota: seat {} on {} was refused on {from} ({msg}) and has no fallback left to move to.{skipped} Its notes are held and tried again every {:?}.",
                        seat.name(),
                        self.cfg.host,
                        self.opts.quota_retry
                    );
                    self.tell(seat.name(), Kind::Note, None, body).await;
                }
                false
            }
        }
    }
}

/// Maximum deliveries sharing one `CannotStart` notice group so `wait_for` and the
/// notice body always fit comfortably inside the first release index chunk (hgl-ai#764).
pub(crate) const MAX_CANNOT_START_GROUP: usize = 256;

/// Partition `ds` into `CannotStart` release items, optionally capping each notice group
/// to `max_group` deliveries (used by headless seats so `wait_for` always fits inside the
/// first release index chunk; ordinary seats pass `None` to keep one notice per failed
/// turn).
pub(crate) fn cannot_start_releases<D: DeliveryApi>(
    host: &str,
    seat: &Seat,
    target: &Target,
    msg: &str,
    mut ds: Vec<Arc<D>>,
    max_group: Option<usize>,
) -> Vec<PendingRelease<D>> {
    ds.sort_by_key(|d| d.seq());
    let msg: String = msg.chars().take(500).collect();
    let now = chrono::Utc::now();
    let chunk_size = max_group.unwrap_or_else(|| ds.len().max(1)).max(1);
    let mut out = Vec::with_capacity(ds.len());
    for group in ds.chunks(chunk_size) {
        let seqs: Vec<u64> = group.iter().map(|d| d.seq()).collect();
        let mut listed = String::new();
        let mut omitted = 0usize;
        for (i, d) in group.iter().enumerate() {
            let entry = format!("seq {} {} from {}", d.seq(), d.note().kind, d.note().sender);
            let sep = if i == 0 { "" } else { "; " };
            if listed.len() + sep.len() + entry.len() > (64usize << 10) {
                omitted = group.len() - i;
                break;
            }
            listed.push_str(sep);
            listed.push_str(&entry);
        }
        if omitted > 0 {
            listed.push_str(&format!("; ... ({omitted} more)"));
        }
        let body = format!(
            "[bridge] {host}/{seat}: cannot start a turn in {target}: {msg}. A retry would fail alike, so its notes are dropped, not retried: {listed}. Fix the cause and send them again."
        );
        let notice = Arc::new(hgl_ai_bus::PendingNotice {
            id: hgl_ai_proto::cannot_start_notice_id(seat, &seqs),
            reason: hgl_ai_bus::NoticeReason::CannotStart,
            wait_for: seqs.iter().copied().collect(),
            after_seq: seqs.iter().copied().max().unwrap_or(0),
            from: seat.clone(),
            task: target.task().cloned(),
            body,
            created_at: now,
        });
        for d in group {
            out.push(PendingRelease::cannot_start(
                Arc::clone(d),
                Arc::clone(&notice),
            ));
        }
    }
    out
}

// A known replacement stream can reuse a sequence. Drop the obsolete
// delivery locally without acknowledging or settling anything in that stream.
fn obsolete_review(published: Option<i64>, generation: Option<i64>) -> bool {
    published
        .zip(generation)
        .is_some_and(|(at, start)| at < start)
}

#[test]
fn only_a_known_older_delivery_is_retired() {
    assert!(obsolete_review(Some(9), Some(10)));
    assert!(!obsolete_review(Some(10), Some(10)));
    assert!(!obsolete_review(Some(11), Some(10)));
    assert!(!obsolete_review(Some(9), None));
    assert!(!obsolete_review(None, Some(10)));
}

/// The review sets among `pending` (hgl-ai#1769), by repository and set id: the pull
/// requests each lists, and the indexes of its notes here that are not held.
type Sets = HashMap<(String, u64), (Vec<u64>, Vec<usize>)>;

fn review_sets<D: crate::bus::DeliveryApi>(pending: &[Arc<D>], held: &[bool]) -> Sets {
    let mut sets = Sets::new();
    for (j, d) in pending.iter().enumerate() {
        if held[j] {
            continue;
        }
        if let Some((key, listed)) = review_set(d.note()) {
            sets.entry(key)
                .or_insert_with(|| (listed, Vec::new()))
                .1
                .push(j);
        }
    }
    sets
}

/// A `review` note's set: its repository and id, and the pull requests it lists.
pub(crate) fn review_set(note: &hgl_ai_proto::Note) -> Option<((String, u64), Vec<u64>)> {
    if note.kind != Kind::Review {
        return None;
    }
    let set = note.review.as_ref()?.set.as_ref()?;
    Some((
        (note.repo.clone()?, set.id),
        set.members.iter().map(|m| m.pr).collect(),
    ))
}
