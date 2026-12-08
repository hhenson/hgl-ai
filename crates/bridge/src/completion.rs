use super::*;
use crate::inbox_record::PendingRelease;
use crate::turn::{Ending, Failure};

/// A builder's receipt or coordinator build-recovery expiry reaches a task as the same
/// bounded summary the CLI prints. Completion references are resolved into `resolved_receipts`
/// before prompt construction and rendered there.
pub(super) fn render_receipt(note: &hgl_ai_proto::Note) -> Option<String> {
    if note.kind != Kind::Receipt {
        return None;
    }
    if note.sender.as_str().starts_with("builder-") {
        let summary: hgl_ai_proto::build::Summary = serde_json::from_str(note.body.trim()).ok()?;
        return Some(hgl_ai_proto::render::render(&summary));
    }
    if let Ok(hgl_ai_proto::build::BuildRecovery::Expired { summary, .. }) =
        serde_json::from_str::<hgl_ai_proto::build::BuildRecovery>(note.body.trim())
    {
        return Some(hgl_ai_proto::render::render(&summary));
    }
    None
}

impl<B: BusApi> Bridge<B> {
    /// Start the next turn from `pending`: the first group of notes sharing a target that
    /// is not busy. A note of a task whose tree a queued `assign` or `review` makes joins
    /// that tree's turn. While the gate is closed (ROLE-18, ROLE-19) a note that would make
    /// a new tree stays held in `pending`, kept alive, until it opens: an `assign` under
    /// `drain` or low disk, any new tree (a review, a moved task's tree) under low disk.
    /// Nothing starts during a quota hold, or while the dispatch hold covers the seat
    /// (hgl-ai#1154), read again right before a turn starts.
    pub(super) async fn start_next(
        self: &Arc<Self>,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        control: &watch::Receiver<RunState>,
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
        if st.hold.held() && self.hold_check(seat, st, false).await {
            return None;
        }
        let mut plans: Vec<turn::Plan> = st
            .pending
            .iter()
            .map(|d| self.plan(seat, d.note()))
            .collect();
        // A note for no tree yet, of a task whose tree a queued note makes: into that turn.
        let makers: Vec<(TaskKey, Target)> = plans
            .iter()
            .filter(|p| p.create.is_some())
            .filter_map(|p| Some((p.target.task()?.clone(), p.target.clone())))
            .collect();
        for (d, p) in st.pending.iter().zip(plans.iter_mut()) {
            if p.target == Target::Inbox
                && let Some(t) = d.note().task()
                && let Some((_, target)) = makers.iter().find(|(k, _)| *k == t)
            {
                p.target = target.clone();
            }
        }
        let mut gate = None;
        let mut held = Vec::with_capacity(plans.len());
        for (d, p) in st.pending.iter().zip(&plans) {
            let new_tree = match &p.target {
                Target::Tree { task, review } => {
                    p.create.is_some()
                        && (*review || self.trees.existing(seat.name(), task, *review).is_none())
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
            held.push(gated);
        }
        // A note that joins a held maker's tree is held with it.
        let held_targets: HashSet<Target> = plans
            .iter()
            .zip(&held)
            .filter(|(p, h)| **h && p.create.is_some())
            .map(|(p, _)| p.target.clone())
            .collect();
        for (p, h) in plans.iter().zip(held.iter_mut()) {
            if !*h && p.create.is_none() && held_targets.contains(&p.target) {
                *h = true;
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
            self.bus
                .hosts()
                .await
                .unwrap_or_default()
                .into_iter()
                .flat_map(|h| h.seats)
                .filter(|s| s.role == Role::Triage)
                .map(|s| s.seat)
                .chain(
                    self.cfg
                        .seats
                        .iter()
                        .filter(|s| s.role == Role::Triage)
                        .map(|s| s.name.clone()),
                )
                .collect()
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
                if held[j] || plans[j].target != plans[i].target {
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
                                || self.trees.existing(seat.name(), &task, true).is_some()
                        }));
                high |= note.priority == hgl_ai_proto::NotePriority::High
                    && note.may_prioritize(
                        &controller,
                        note.sender.as_str() == "triage" || triage_seats.contains(&note.sender),
                        seat.name(),
                    );
            }
            if best.is_none_or(|(_, f, h, seq)| {
                (followup, high) > (f, h) || ((followup, high) == (f, h) && first < seq)
            }) {
                best = Some((i, followup, high, first));
            }
        }
        let idx = best?.0;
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
        let target = plans[idx].target.clone();
        let mut group = Vec::new();
        let mut creates = Vec::new();
        let mut rest = Vec::new();
        for ((d, p), h) in st.pending.drain(..).zip(plans).zip(held) {
            if p.target == target && !h {
                creates.push((d.seq(), p.create));
                group.push(d);
            } else {
                rest.push(d);
            }
        }
        st.pending = rest;
        // A deferred or redelivered note may have arrived after a newer one.
        group.sort_by_key(|d| d.seq());
        if let Target::Tree { task, review } = &target {
            // A turn of the task after its end is a restart: the tree is its now, not a
            // removal still owed (older notes of the task are moot, so these are later).
            lock(&seat.cleanup).settle(task, *review);
        }
        let create = turn::choose_create(creates);
        // The tree the turn runs in: one kept from before (a review always gets a new one),
        // or the one its creating note makes.
        let start = match &target {
            Target::Inbox => None,
            Target::Tree { task, review } => {
                let fresh = matches!(create, Some((_, Create::Review { .. })));
                match self.trees.existing(seat.name(), task, *review) {
                    Some(dir) if !fresh => hgl_ai_tree::read_task(&dir).ok().and_then(|f| f.seq),
                    _ => create.as_ref().map(|(seq, _)| *seq),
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
            })
            .map(|d| d.seq())
            .max();
        let tick_notes: Vec<_> = tick
            .into_iter()
            .flat_map(|seq| st.tick_batch.range(..seq))
            .map(|(_, d)| (d.seq(), d.delivered(), d.note().clone()))
            .collect();
        let tick_seqs: Vec<u64> = tick_notes.iter().map(|(seq, _, _)| *seq).collect();
        let notes = group
            .iter()
            .map(|d| (d.seq(), d.delivered(), d.note().clone()))
            .collect();
        let resolved_receipts: HashMap<u64, hgl_ai_proto::build::Summary> = group
            .iter()
            .map(|d| d.seq())
            .chain(tick_seqs.iter().copied())
            .filter_map(|seq| {
                st.resolved_receipts
                    .get(&seq)
                    .map(|r| (seq, r.summary.clone()))
            })
            .collect();
        let (stop_tx, stop_rx) = watch::channel(Stop::None);
        let slot = TreeSlot::default();
        let job = turn::Job {
            seat: seat.clone(),
            target: target.clone(),
            create,
            notes,
            tick_notes,
            resolved_receipts,
            hold,
            mode,
            binding_idx,
            stop: stop_rx,
            slot: slot.clone(),
        };
        let handle = tokio::spawn(self.clone().turn(job));
        drop(lost);
        drop(state);
        Some(Running {
            tick_seqs,
            target,
            start,
            deliveries: Arc::new(Mutex::new(group)),
            stop: stop_tx,
            handle,
            slot,
        })
    }

    /// Settle the notes of an ended turn by its outcome; `end` is the stream sequence of
    /// the ending note that stopped it, if one did. A real failure is counted and naked (or
    /// dead-lettered); an administrative hold keeps the notes in `pending`, alive, and spends
    /// no delivery (PROTO-8).
    pub(super) async fn finish(
        &self,
        seat: &Arc<SeatRt>,
        r: Running<B::Delivery>,
        out: std::result::Result<TurnOut, JoinError>,
        st: &mut SeatState<B::Delivery>,
        end: Option<u64>,
        control: &watch::Receiver<RunState>,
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
                if d.seq() < e {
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
                if end.is_none()
                    && let Target::Tree {
                        task,
                        review: false,
                    } = &r.target
                    && let Some(assign_seq) = ds
                        .iter()
                        .filter(|d| d.note().kind == Kind::Assign)
                        .map(|d| d.seq())
                        .max()
                {
                    self.mark_assign_done(seat.name(), task, assign_seq).await;
                }
                // Complete the batch before acknowledging the tick. A crash or a
                // lost ack leaves the remaining originals and their tick replayable.
                let complete = self.settle_tick_batch(seat, st, &r.tick_seqs, &ds).await;
                if complete {
                    for &seq in &r.tick_seqs {
                        if let Some(resolved) = st.resolved_receipts.remove(&seq)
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
                    if !complete && d.note().kind == Kind::Tick {
                        let _ = d.nak(self.opts.nak_delay).await;
                    } else {
                        if let Some(resolved) = st.resolved_receipts.remove(&d.seq())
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
                    if end.is_none_or(|e| d.seq() < e) {
                        st.resolved_receipts.remove(&d.seq());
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
                let ds = newest(ds);
                let releases = cannot_start_releases(
                    &self.cfg.host,
                    seat.name(),
                    &r.target,
                    &msg,
                    ds,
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
                    st.resolved_receipts.remove(&d.seq());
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

    /// Record on disk and in `HGL_TREES` that the `assign` at `seq` completed cleanly so a
    /// redelivery after a lost ack or restart starts no second turn (hgl-ai#467).
    async fn mark_assign_done(&self, seat: &Seat, task: &TaskKey, seq: u64) {
        let Ok(dir) = self.trees.layout().task_dir(seat, task, false) else {
            return;
        };
        let key = hgl_ai_proto::tree_key(self.trees.host(), seat, task, false);
        let _reg = self.registry_lock(&key).await;
        let Ok(mut f) = hgl_ai_tree::read_task(&dir) else {
            return;
        };
        if f.assign_done_seq.is_some_and(|done| done >= seq) {
            return;
        }
        f.assign_done_seq = Some(seq);
        if let Err(e) = hgl_ai_tree::write_task(&dir, &f) {
            tracing::warn!(target: "hgl_ai_bridge", %seat, %task, seq, "recording completed assign: {e}");
            return;
        }
        let size_dir = dir.clone();
        let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&size_dir))
            .await
            .unwrap_or(0);
        let rec = self.trees.record(&dir, &f, size);
        if let Err(e) = self.bus.tree_put(&rec).await {
            tracing::warn!(target: "hgl_ai_bridge", %seat, %task, seq, "registering completed assign: {e}");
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
                    st.resolved_receipts.remove(&d.seq());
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
                        let releases = newest(ds.to_vec()).into_iter().map(PendingRelease::ack);
                        self.release(seat, st, releases).await;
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

    /// Retry the failed events whose hub publish did not confirm. On confirmation, the
    /// holdings' notes are released; on failure the publish is tried again after
    /// `hub_retry`. The same event id is reused, so a duplicate is dropped by the hub.
    pub(super) async fn flush_failed_reports(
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
                    releases.extend(report.deliveries.into_iter().map(PendingRelease::ack));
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
            self.release(seat, st, releases).await;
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
    fn login_source(&self, binding: &hgl_ai_config::Binding) -> Option<hgl_ai_usage::Sources> {
        let source = &self.opts.usage_sources;
        match binding.profile.as_ref() {
            None => Some(source.clone()),
            Some(name) => crate::seatbelt::checked_login_dir(&self.cfg, name)
                .ok()
                .map(|dir| source.claude_login(&dir)),
        }
    }

    async fn failover(
        &self,
        seat: &Arc<SeatRt>,
        used: usize,
        msg: &str,
        target: &Target,
        control: &watch::Receiver<RunState>,
    ) -> bool {
        let cur = self
            .cfg
            .resolve(&seat.binding_at(used))
            .ok()
            .map(|r| r.family);
        let current_binding = seat.binding_at(used);
        let current_source = self.login_source(&current_binding);
        let compare_accounts = current_binding.runtime == Runtime::Claude
            && (current_binding.profile.is_some()
                || seat
                    .cfg
                    .fallback
                    .iter()
                    .skip(used)
                    .any(|b| b.runtime == Runtime::Claude && b.profile.is_some()));
        let current_account =
            if let Some(source) = current_source.as_ref().filter(|_| compare_accounts) {
                hgl_ai_usage::fingerprint(source, current_binding.runtime)
                    .await
                    .ok()
            } else {
                None
            };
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
            if b.runtime == Runtime::Claude
                && current_binding.runtime == Runtime::Claude
                && current_binding.profile.as_ref().is_some_and(|name| {
                    self.cfg
                        .profile
                        .get(name)
                        .is_some_and(|p| p.config_dir.is_some())
                })
                && current_source.is_none()
                && self.login_source(&b).is_some()
            {
                skipped.push(format!("{} (refused login unavailable)", self.describe(&b)));
                continue;
            }
            if b.profile.as_ref().is_some_and(|name| {
                self.cfg
                    .profile
                    .get(name)
                    .is_some_and(|p| p.config_dir.is_some())
            }) && self.login_source(&b).is_none()
            {
                skipped.push(format!("{} (invalid login directory)", self.describe(&b)));
                continue;
            }
            if b.runtime == Runtime::Claude
                && b.runtime == current_binding.runtime
                && (b.profile.is_some() || current_binding.profile.is_some())
                && current_source.is_some()
                && let Some(source) = self.login_source(&b)
            {
                let other = hgl_ai_usage::fingerprint(&source, b.runtime).await.ok();
                if current_account.is_none() || other.is_none() || other == current_account {
                    skipped.push(format!(
                        "{} (same or unresolved account)",
                        self.describe(&b)
                    ));
                    continue;
                }
            }
            match self.role9_block(seat, target, cur, family).await {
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

    /// Why moving the turn of `target` from family `cur` to `to` would break ROLE-11, if it
    /// would. A review keeps the family the controller gave it (it was chosen to differ from
    /// the author's). An implementor's task must leave a live reviewer family that is none of
    /// its authors'. Unknown (the hub unreadable, no reviewer live): allowed.
    async fn role9_block(
        &self,
        seat: &SeatRt,
        target: &Target,
        cur: Option<Family>,
        to: Family,
    ) -> Option<String> {
        let Target::Tree { task, review } = target else {
            return None;
        };
        if *review {
            if Some(to) == cur {
                return None;
            }
            return Some(format!(
                "a review keeps its family ({}), which differs from the author's",
                cur.map(|f| f.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ));
        }
        let mut authors: HashSet<Family> = HashSet::new();
        if let Some(dir) = self.trees.existing(seat.name(), task, false)
            && let Ok(f) = hgl_ai_tree::read_task(&dir)
        {
            authors.extend(f.families);
        }
        if Some(to) == cur && authors.contains(&to) {
            return None;
        }
        authors.insert(to);
        let reviewers: HashSet<Family> = match self.bus.hosts().await {
            Ok(hosts) => hosts
                .iter()
                .flat_map(|h| h.seats.iter())
                .filter(|s| s.role == Role::Reviewer)
                .map(|s| s.family)
                .collect(),
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    "reading the hosts for ROLE-11: {e}; not checked"
                );
                return None;
            }
        };
        if reviewers.is_empty() || reviewers.iter().any(|f| !authors.contains(f)) {
            return None;
        }
        let mut names: Vec<String> = reviewers.iter().map(|f| f.to_string()).collect();
        names.sort();
        Some(format!(
            "every live reviewer family ({}) would then be among the task's authors",
            names.join(", ")
        ))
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
