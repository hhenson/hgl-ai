use super::*;
use crate::cleanup::{CheckoutGeneration, FailedStep, Owed, Receipt, cleanup_id};
use hgl_ai_bus::{DeliveryStamp, power::DisplacedTree};
use hgl_ai_proto::task_tree::Removed;

// Only NotFound proves absence. In particular a broken symlink still
// occupies the task path and a metadata error cannot authorize tree_del.
fn checkout_present(dir: &std::path::Path) -> std::io::Result<bool> {
    match dir.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// After a handover the final rmdir can still be outstanding even
// though the generation has been deregistered and its receipt sent.
// A later end can ignore an empty directory without touching it.
fn end_target_present(dir: &std::path::Path) -> std::io::Result<bool> {
    match dir.symlink_metadata() {
        Ok(m) if m.is_dir() => Ok(std::fs::read_dir(dir)?.next().transpose()?.is_some()),
        Ok(_) => Err(std::io::Error::other("expected a checkout directory")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// The tree service can also return None on a failed metadata read.
fn checked_removal(
    dir: &std::path::Path,
    removed: Option<Removed>,
) -> std::result::Result<Option<Removed>, String> {
    if removed.is_none() {
        match checkout_present(dir) {
            Ok(false) => {}
            Ok(true) => return Err("checkout still present after removal".into()),
            Err(e) => return Err(format!("confirming checkout removal: {e}")),
        }
    }
    Ok(removed)
}

fn local_result(rm: &Removed, root: &std::path::Path) -> String {
    let mut details = format!(
        "freed {}",
        hgl_ai_proto::render::human_bytes(rm.freed_bytes)
    );
    if let Some(path) = rm.salvage.as_ref().and_then(|p| p.strip_prefix(root).ok()) {
        details.push_str(&format!("; salvage: {}", path.display()));
    }
    details
}

fn cleanup_diagnostic(error: &str) -> String {
    let prefix: String = error.chars().take(4096).collect();
    hgl_ai_proto::redact::single_line(&prefix, 1024)
}

/// Validate the actual encoded envelope, including on replay of a legacy
/// journal that can contain unbounded Git output.
fn cleanup_note(
    seat: &Seat,
    to: Seat,
    task: Option<&TaskKey>,
    body: &str,
) -> hgl_ai_bus::Result<Note> {
    let body = if body.len() > 16 * 1024 {
        format!(
            "{}… [truncated]",
            body.chars().take(4096).collect::<String>()
        )
    } else {
        body.to_owned()
    };
    let mut note = Note::new(seat.clone(), to, Kind::Done, body);
    if let Some(task) = task {
        note.repo = Some(task.repo.clone());
        note.issue = task.issue;
    }
    hgl_ai_bus::check_note(&note)?;
    Ok(note)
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
            inbox.configure_headless();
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
        if st.failed_acks.contains_key(&d.stamp()) {
            if d.ack().await.is_ok() {
                st.failed_acks.remove(&d.stamp());
                st.watch.confirmed(d.stamp());
            }
            return;
        }
        // A handle buffered before this bridge's confirmed ack or term of the same note:
        // the note is done, and must not be held or run again (hgl-ai#731, #764).
        if let Some(is_term) = st.watch.was_settled(d.stamp()) {
            let _ = if is_term {
                d.term().await
            } else {
                d.ack().await
            };
            return;
        }
        // A redelivery of a note already held: keep the newest handle, run it once.
        if let Some(p) = st.pending.iter_mut().find(|p| p.same_delivery(&d)) {
            *p = d;
            return;
        }
        if let Some(r) = st
            .releasing
            .iter_mut()
            .find(|r| r.delivery.same_delivery(&d))
        {
            r.delivery = d;
            return;
        }
        if let Some(p) = st
            .failed_reports
            .iter_mut()
            .flat_map(|report| &mut report.deliveries)
            .find(|p| p.same_delivery(&d))
        {
            *p = d;
            return;
        }
        if let Some(p) = st.tick_batch.get_mut(&seq).filter(|p| p.same_delivery(&d)) {
            // A settling entry stays: its ack may have been taken even so.
            *p = d;
            return;
        }
        if let Some((p, _)) = st.deferred.iter_mut().find(|(p, _)| p.same_delivery(&d)) {
            *p = d;
            return;
        }
        if let Some(r) = st.running.as_ref() {
            let mut ds = lock(&r.deliveries);
            if ds.iter().any(|x| x.same_delivery(&d)) {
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
        if matches!(d.note().kind, Kind::Assign | Kind::Sendback)
            && let Some(task) = d.note().task()
            && st.finishing_assigns.contains(&(task.clone(), d.stamp()))
        {
            let delivery = d.stamp();
            let result = match self.bus.ended_get(seat.name(), &task).await {
                Ok(Some(end)) if end > seq => Ok(()),
                Ok(_) => self.finish_handoff(seat.name(), &task, &d).await,
                Err(e) => Err(e.into()),
            };
            if let Err(e) = result {
                tracing::warn!(seat = %seat.name(), %task, seq, "repairing completed assign: {e}");
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            } else {
                st.finishing_assigns.remove(&(task, delivery));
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
            if !st.observe_release_stream(d.stamp().stream_created) {
                // A handle buffered from a retired consumer cannot authorize
                // a turn or a settlement on its successor.
                return;
            }
            if let Some(decision) = st.release.state.decision_for(d.stamp()) {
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
        // A child command concerns an existing turn, even under a dispatch hold.
        // Never deliver malformed or unauthenticated controls to the model.
        if children::Request::envelope(d.note()) {
            if let Err(e) = self
                .child_request(seat.name(), &*d, st.running.as_mut())
                .await
            {
                tracing::warn!(seq, "turn child request failed: {e}");
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            } else {
                self.ack_direct(seat, st, &d).await;
            }
            return;
        }
        // The dispatch hold (hgl-ai#1154): looked at once it clears, in order.
        if self.hold_back(seat, st, &d).await {
            return;
        }
        let wide_review = d.note().is_wide_review();
        if wide_review {
            // Completion relies on the coordinator's identity to retire an audit.
            // Bridge shutdown returns deferred deliveries to the broker.
            let Ok(coordinator) = self.cfg.github.coordinator(false) else {
                tracing::debug!(%seq, "wide review held until github.coord_seat is valid");
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            };
            if d.note().sender != coordinator {
                tracing::warn!(%seq, "wide review from an unexpected seat; terminated");
                let _ = d.term().await;
                return;
            }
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
        if let Some(task) = d.note().task() {
            // Some legacy repository names (such as owner-qualified names) still
            // have a usable end key. They must go through normal end suppression.
            if d.note().kind.ends_task()
                && hgl_ai_proto::check_task_repo(&task.repo).is_err()
                && hgl_ai_bus::check_kv_key(&hgl_ai_proto::ended_key(seat.name(), &task)).is_err()
            {
                self.ack_ending(seat, st, d, &task).await;
                return;
            }
            // The retained report is the discard decision. Check it before
            // admission, even if the winning assignment has not replayed yet.
            if d.note().kind == Kind::Assign {
                match self.reported_drop(seat.name(), &task, &d).await {
                    Ok(true) => {
                        self.ack_direct(seat, st, &d).await;
                        return;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(seat = %seat.name(), seq, %task, "checking assign report: {e}");
                        st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                        return;
                    }
                }
            }
            if let Err(e) = self.recover_missing(seat, st, &task).await {
                tracing::warn!(seat = %seat.name(), %task, "recovering cleanup result: {e}");
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
            let known_end = match self.known_end(seat, &task, seq).await {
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
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq, kind = %d.note().kind, %task, "an ending note whose end is recorded already");
                    self.ack_ending(seat, st, d, &task).await;
                    return;
                }
                Ok(end) => end,
                Err(e) => {
                    // Without the hub's answer the note may be moot: no turn; held, kept
                    // alive, and looked at again (no delivery spent, PROTO-8).
                    tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), seq, %task, "reading {}: {e}; held, looked at again in {:?}", hgl_ai_proto::KV_ENDED, self.opts.hub_retry);
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                }
            };
            // Reject duplicates before leaving evidence of a runnable buffer.
            if d.note().kind == Kind::Assign {
                let effective_end = known_end.max(lock(&seat.ended).get(&task));
                match self
                    .held_assign_reason(seat, &task, d.stamp(), effective_end, st)
                    .await
                {
                    Ok(Some(why)) => {
                        self.drop_assign(seat, d, &task, &why, st).await;
                        return;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), seq, %task, "checking assignment: {e}; held, looked at again in {:?}", self.opts.hub_retry);
                        st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                        return;
                    }
                }
            }
            if matches!(d.note().kind, Kind::Assign | Kind::Sendback)
                && self.roles.reserves_work_slot(seat.config())
                && let Some(bus) = self.bus.jetstream_hub()
            {
                let buffered = Box::pin(async {
                    let token = self.confirm_seat_lease(seat).await?;
                    bus.buffer_handoff(seat.name(), &task, d.stamp(), &token)
                        .await
                })
                .await;
                match buffered {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(seat = %seat.name(), %task, seq, "handoff expired before buffering");
                        return;
                    }
                    Err(e) => {
                        tracing::warn!(seat = %seat.name(), %task, seq, "recording buffered handoff: {e}");
                        st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                        return;
                    }
                }
            }
            if wide_review {
                let mut done =
                    known_end == Some(seq) || lock(&seat.cleanup).audit(&task, seq).is_some();
                if !done {
                    // A predecessor may have finished the review while
                    // HGL_ENDED was unavailable. Its journal is host-local.
                    let Ok(trees) = self.bus.trees().await else {
                        st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                        return;
                    };
                    done = trees.iter().any(|r| {
                        r.review
                            && r.seat == *seat.name()
                            && r.task == task
                            && r.assign_done_seq == Some(seq)
                    });
                }
                if done {
                    if self.replay_audit(seat, &task, seq).await {
                        self.ack_direct(seat, st, &d).await;
                    } else {
                        st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    }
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
            && (*control.borrow() != RunState::Serving || *seat.lost.borrow())
        {
            st.pending.push(d);
        } else if seat.cfg.headless && self.defer_delivery(st, &d).await {
            if let Some(resolved) = resolved_receipt {
                st.resolved_receipts.insert(d.stamp(), resolved);
            }
            st.tick_batch.insert(seq, d);
        } else {
            if let Some(resolved) = resolved_receipt {
                st.resolved_receipts.insert(d.stamp(), resolved);
            }
            st.pending.push(d);
        }
        #[cfg(feature = "test-util")]
        if st.pending.last().is_some_and(|d| d.seq() == seq) {
            self.bus.delivery_queued(seq);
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
        let active_matches = |stamp: hgl_ai_bus::DeliveryStamp| {
            stamp != d.stamp()
                && st
                    .resolved_receipts
                    .get(&stamp)
                    .and_then(|r| r.dedup_key.as_ref())
                    == Some(key)
        };
        if st.pending.iter().any(|p| active_matches(p.stamp()))
            || st.tick_batch.values().any(|s| active_matches(s.stamp()))
            || st
                .releasing
                .iter()
                .any(|r| active_matches(r.delivery.stamp()))
            || st.running.as_ref().is_some_and(|r| {
                lock(&r.deliveries)
                    .iter()
                    .any(|x| active_matches(x.stamp()))
            })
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
            && let Some(prior) = self
                .bus
                .retained_note_on(&subject, key.delivery, &msg_id)
                .await?
            && prior.seq < seq
            && prior.seq <= floor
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
        delivery: hgl_ai_bus::DeliveryStamp,
        ended: Option<u64>,
        st: &SeatState<B::Delivery>,
    ) -> Result<Option<String>> {
        let seq = delivery.seq;
        let live = |tree_seq: Option<u64>| ended.is_none_or(|e| tree_seq.is_some_and(|s| s > e));
        // Even a duplicate dropped for other work on this seat can advance
        // the inbox floor. Finish any interrupted shared commit first.
        let proven = self
            .bus
            .recover_assign_completion(seat.name(), task, delivery)
            .await?;
        let repairs = st
            .finishing_assigns
            .iter()
            .filter(|(t, _)| t == task)
            .map(|(_, d)| d);
        if repairs
            .clone()
            .any(|d| d.stream_created != delivery.stream_created)
        {
            return Err(BridgeError::Invalid(
                "waiting for earlier stream completion".into(),
            ));
        }
        if let Some(held) = repairs.map(|d| d.seq).max()
            && live(Some(held))
        {
            // A scoped landing may already have removed the old tree while
            // its completion receipt is still owed. Recheck newer intent
            // after repair, when the remaining trees can decide admission.
            if seq > held {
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
            && live(r.start.max(r.assign).map(|s| s.seq))
        {
            // The same assignment in a running turn (or interrupted in this tree
            // while a follow-up runs ahead of its replay) must wait, not drop.
            if r.start == Some(delivery) || r.assign == Some(delivery) {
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
        let stream = (delivery.stream_created > 0).then_some(delivery.stream_created);
        let done = |r: &hgl_ai_proto::TreeRecord| {
            r.assign_done_stream == stream && r.assign_done_seq == Some(seq)
        };
        let records = recs.iter().filter(|r| {
            r.seat == *seat.name()
                && r.task == *task
                && !r.review
                && live(r.handoff_seq.or(r.assign_seq).or(r.seq))
        });
        // A task file that exists but cannot be read may need its own
        // marker repaired. Don't turn a failed read into a foreign replay.
        let file = self.roles.task_file(seat.name(), task, false)?;
        if proven {
            // The former host completed the turn but may have handed the
            // seat over before registering it. Repair only a matching tree.
            for rec in records.clone().filter(|r| {
                r.host != self.cfg.host
                    && r.notes_stream == stream
                    && !done(r)
                    && (r.assign_seq.or(r.handoff_seq).or(r.seq) == Some(seq))
            }) {
                self.bus.repair_tree_assignment(rec, seq).await?;
            }
        }
        if let Some(file) = file.filter(|f| live(f.effective_seq())) {
            let local = file.assign_done_stream == stream && file.assign_done_seq == Some(seq);
            let registered = records.clone().any(|r| {
                r.host == self.cfg.host
                    && r.seq == file.seq
                    && r.created_at == file.created_at
                    && done(r)
            });
            // A restart can find either half of the completion. An unfinished
            // local tree alone cannot authorize a rerun on this host (#1613).
            let completed = proven || records.clone().any(done);
            if local
                || (completed
                    && file.notes_stream == stream
                    && file.assign_seq.or(file.handoff_seq).or(file.seq) == Some(seq))
            {
                if !local || !registered || !proven {
                    self.roles
                        .mark_assign_done(
                            self,
                            seat.name(),
                            task,
                            // Only the redelivered sequence has this broker time.
                            // finish_assign preserves any newer local completion.
                            delivery,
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
        // A newer Sendback can complete on its own while the assignment
        // from an interrupted group is still waiting for redelivery. Only a
        // completion on this delivery's stream counts: a replaced stream
        // reuses sequences, so a bare sequence can name another note.
        if proven
            || self
                .bus
                .legacy_completion(seat.name(), task, delivery)
                .await?
        {
            return Ok(Some(format!(
                "seat {} already completed assign seq {seq}",
                seat.name()
            )));
        }
        for rec in records {
            if done(rec) {
                // A handover during a marker outage can leave just the
                // other host's registry proof. Bind only that exact delivery
                // before settling it on the successor.
                self.bus
                    .assign_done_put(seat.name(), task, delivery)
                    .await?;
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

    fn drop_address(
        &self,
        seat: &Seat,
        task: &TaskKey,
        d: &B::Delivery,
    ) -> hgl_ai_bus::Result<(Seat, String)> {
        let sender = &d.note().sender;
        let to = if sender.is_reserved() || hgl_ai_proto::build::is_build_address(sender) {
            self.cfg.controller()?
        } else {
            sender.clone()
        };
        let id = format!(
            "assign-drop/{seat}/{}/{}/{}",
            task.repo,
            task.issue,
            d.seq()
        );
        Ok((to, id))
    }

    async fn reported_drop(
        &self,
        seat: &Seat,
        task: &TaskKey,
        d: &B::Delivery,
    ) -> hgl_ai_bus::Result<bool> {
        let (to, legacy) = self.drop_address(seat, task, d)?;
        let id = format!("{legacy}/{}", d.stamp().stream_created);
        let from = d.seq().saturating_add(1);
        // A replacement stream cannot contain its predecessor's old-format
        // report. Within the same stream this also covers upgrades in flight.
        let subject = to.subject();
        Ok(self
            .bus
            .retained_note_on(&subject, from, &id)
            .await?
            .is_some()
            || self
                .bus
                .retained_note_on(&subject, from, &legacy)
                .await?
                .is_some())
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
        let result = async {
            let (to, legacy) = self.drop_address(seat.name(), task, &d)?;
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
            let id = format!("{legacy}/{}", d.stamp().stream_created);
            self.bus.send_with_id(&reply, &id).await
        }
        .await;
        if let Err(e) = result {
            tracing::warn!(seat = %seat.name(), seq, %task, "reporting dropped assign: {e}");
            st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            return;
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
        let invalid_repo = hgl_ai_proto::check_task_repo(&task.repo).is_err();
        // A branch recorded in task.json is not enough: a turn may have checked out
        // another PR without updating that record yet.
        let mut matching = [note.kind != Kind::Landed; 2];
        let mut scopes = [None, None];
        if note.kind == Kind::Landed {
            for review in [false, true] {
                let Some(dir) = self.roles.task_dir(seat.name(), &task, review) else {
                    continue;
                };
                let Some(file) = self.roles.read_removal(&dir) else {
                    // A failed read of a possible target is not evidence
                    // that the landing missed, even on a cached-end replay.
                    let possible = if review {
                        note.pr == Some(task.issue) || note.head.is_some()
                    } else {
                        note.branch.is_some()
                    };
                    if possible
                        && !matches!(end_target_present(&dir), Ok(false))
                        && !lock(&seat.cleanup).pending(&task, review, d.stamp())
                    {
                        st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                        return;
                    }
                    continue;
                };
                scopes[review as usize] = if review {
                    file.head.clone()
                } else {
                    file.branch.clone()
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
                    .ended_delivery(seat.name(), &task, d.stamp())
                    .await
                    .is_err()
            {
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
            self.ack_ending(seat, st, d, &task).await;
            return;
        }
        let end = d.seq();
        let stamp = d.stamp();
        // A checkout in a successor stream is outside this end's scope.
        // Do not cache a task-wide end over the successor's lower cursor.
        let mut protected = [false, true].into_iter().any(|review| {
            self.roles
                .task_dir(seat.name(), &task, review)
                .is_some_and(|dir| {
                    if !matching[review as usize] {
                        end_target_present(&dir).unwrap_or(true)
                    } else {
                        self.roles
                            .read_removal(&dir)
                            .is_some_and(|f| f.notes_stream > Some(stamp.stream_created))
                    }
                })
        });
        let ends = |start: Option<hgl_ai_bus::DeliveryStamp>| start.is_none_or(|s| s < stamp);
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
                self.finish(seat, r, out, st, Some(stamp), control).await;
                stopped = true;
            } else {
                protected |= r
                    .start
                    .is_some_and(|start| start.stream_created > stamp.stream_created);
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
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
        }
        if !matching.iter().any(|m| *m) {
            if retry
                && self
                    .bus
                    .ended_delivery(seat.name(), &task, d.stamp())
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
                !protected && p.stamp() < stamp && p.note().task().as_ref() == Some(&task)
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
        let mut failures = Vec::new();
        let mut cleared = Vec::new();
        let mut completed = Vec::new();
        for review in [false, true] {
            if invalid_repo || !matching[review as usize] {
                continue;
            }
            // After a failed end write the journal already owns this
            // removal. A replay must not turn its recovery into another
            // initial receipt with the same ID.
            if lock(&seat.cleanup).pending(&task, review, stamp) {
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
            let expected = scopes[review as usize].take();
            let Some(dir) = self.roles.task_dir(seat.name(), &task, review) else {
                continue;
            };
            let exists = match end_target_present(&dir) {
                Ok(exists) => exists,
                Err(_) => {
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                }
            };
            let mut generation = None;
            if exists {
                let Some(file) = self.roles.read_removal(&dir) else {
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                };
                if file.seat != *seat.name()
                    || file.task() != task
                    || file.review != review
                    || (note.kind == Kind::Landed
                        && (if review { &file.head } else { &file.branch }) != &expected)
                {
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                }
                let Some(start) = DeliveryStamp::checkout(&file, stamp.stream_created) else {
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                };
                if start >= stamp {
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), seq = end, ?start, %target, "a tree made after this end; left alone");
                    continue;
                }
                generation = Some(CheckoutGeneration::from(&file));
                if let Err(e) = lock(&seat.cleanup).begin_removal(
                    &task,
                    review,
                    stamp,
                    expected.as_deref(),
                    generation.clone(),
                ) {
                    tracing::warn!(seat = %seat.name(), %task, "journaling cleanup intent: {e}");
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                }
            }
            let (local, result) = if exists {
                self.remove_checkout(seat, &task, review, &dir, stamp, generation.as_ref())
                    .await
            } else {
                (None, Ok(()))
            };
            removed.extend(local);
            match result {
                Err((step, e)) => {
                    let e = cleanup_diagnostic(&e);
                    errors.push(format!(
                        "{e} (the removal is tried again every {:?} until it works)",
                        self.opts.cleanup_retry
                    ));
                    if let Err(error) =
                        lock(&seat.cleanup).first_failure(&task, review, stamp, step, &e)
                    {
                        tracing::warn!(%task, "saving cleanup failure: {error}");
                        st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                        return;
                    }
                    failures.push(review);
                }
                Ok(()) => {
                    if exists {
                        completed.push(review);
                    }
                    if !review {
                        self.retire_assignment(seat, st, &task, stamp).await;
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
        if !completed.is_empty() || stopped || !errors.is_empty() {
            let body = service::cleanup_body(
                &self.cfg.host,
                seat.name(),
                &note,
                &task,
                &removed,
                stopped,
                &errors,
                self.roles.work_root(),
            );
            let id = cleanup_id(&self.cfg.host, seat.name(), stamp);
            let receipt = match self.cleanup_receipt(seat.name(), &task, id, body).await {
                Ok(receipt) => receipt,
                Err(e) => {
                    tracing::warn!(%task, "preparing cleanup receipt: {e}");
                    st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                    return;
                }
            };
            let saved = lock(&seat.cleanup).record_end(receipt, stamp, completed, failures);
            if let Err(e) = saved {
                tracing::warn!(seat = %seat.name(), %task, "saving the cleanup result: {e}");
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
                return;
            }
            self.flush_cleanup_reports(seat).await;
        }
        let recorded = if protected && !retry {
            Ok(())
        } else {
            self.bus.ended_delivery(seat.name(), &task, d.stamp()).await
        };
        match recorded {
            Ok(()) => {
                self.ack_ending(seat, st, d, &task).await;
            }
            Err(e) => {
                // Done again later, the note finds nothing left to remove and records the end.
                tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), %task, "recording the end in {}: {e}; held, done again in {:?}", hgl_ai_proto::KV_ENDED, self.opts.hub_retry);
                st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            }
        }
    }

    /// A retained ending note carries the outstanding report until publication succeeds.
    async fn ack_ending(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        d: Arc<B::Delivery>,
        task: &TaskKey,
    ) {
        if hgl_ai_proto::check_task_repo(&task.repo).is_err()
            && let Err(e) = self
                .report_invalid_cleanup(seat.name(), task, d.stamp())
                .await
        {
            tracing::warn!(seq = d.seq(), seat = %seat.name(), "reporting a discarded cleanup: {e}");
            st.deferred.push((d, Instant::now() + self.opts.hub_retry));
            return;
        }
        self.ack_direct(seat, st, &d).await;
    }

    /// A branch-scoped landing can remove the assignment's tree while a
    /// review tree survives. No task-wide end will retire this repair.
    async fn retire_assignment(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        task: &TaskKey,
        end: hgl_ai_bus::DeliveryStamp,
    ) {
        let repairs: Vec<_> = st
            .finishing_assigns
            .iter()
            .filter(|(t, d)| t == task && *d < end)
            .map(|(_, d)| *d)
            .collect();
        for delivery in repairs {
            if self
                .bus
                .assign_done_put(seat.name(), task, delivery)
                .await
                .is_err()
            {
                continue;
            }
            st.finishing_assigns.remove(&(task.clone(), delivery));
            if let Some(i) = st
                .deferred
                .iter()
                .position(|(d, _)| d.stamp() == delivery && d.note().task().as_ref() == Some(task))
            {
                let (d, _) = st.deferred.remove(i);
                self.release(seat, st, [crate::inbox_record::PendingRelease::ack(d)])
                    .await;
            }
        }
    }

    /// On redelivery only the journal or shared completion proof applies. A
    /// task file read now could fail or identify a replacement at the same head.
    async fn replay_audit(&self, seat: &SeatRt, task: &TaskKey, seq: u64) -> bool {
        let saved = lock(&seat.cleanup).audit(task, seq);
        if let Some(tree) = saved {
            return self.finish_audit_cleanup(seat, &tree, seq).await;
        }
        self.bus.ended_put(seat.name(), task, seq).await.is_ok()
    }

    /// A successor may have acknowledged the Review before this host could
    /// journal it. No local removal can have started in that window, so look
    /// up only this seat's local audit keys. The registration, never the
    /// directory name, supplies the generation to retire.
    pub(super) async fn recover_audits(&self, seat: &SeatRt) -> bool {
        let tasks = match self.roles.audit_tasks(seat.name()) {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::warn!(seat = %seat.name(), %error, "cannot list local audits");
                return false;
            }
        };
        let mut complete = true;
        for task in tasks {
            let key = hgl_ai_proto::tree_key(&self.cfg.host, seat.name(), &task, true);
            let record = match self.bus.tree_record(&key).await {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%key, %error, "cannot recover completed audit");
                    complete = false;
                    continue;
                }
            };
            let tree = DisplacedTree::from(&record);
            if record.key() == key
                && let Some(seq) = record.assign_done_seq
                && Self::audit_matches(seat, &tree, seq)
                && let Err(error) = lock(&seat.cleanup).begin_audit(&tree, seq)
            {
                // A size-limit rollback can discard the in-memory generation.
                complete = false;
                tracing::warn!(%key, %error, "cannot journal recovered audit");
            }
        }
        complete
    }

    /// With only the local seat lock, never publish completion or consume
    /// the shared registration until the lease holder has recorded the end.
    pub(super) async fn retire_ended_audits(&self, seat: &SeatRt) {
        self.recover_audits(seat).await;
        let owed = lock(&seat.cleanup).list();
        for item in owed {
            let Some(tree) = item.audit else { continue };
            if Self::audit_matches(seat, &tree, item.end)
                && let Ok(Some(end)) = self.bus.ended_get(seat.name(), &tree.task).await
                && end >= item.end
                && lock(&seat.cleanup).begin_audit(&tree, item.end).is_ok()
            {
                self.retire_audit(seat, &tree).await;
            }
        }
    }

    fn audit_matches(seat: &SeatRt, tree: &DisplacedTree, seq: u64) -> bool {
        &tree.seat == seat.name()
            && tree.review
            && tree.task.issue & hgl_ai_proto::WIDE_REVIEW_BIT != 0
            && tree
                .seq
                .max(tree.handoff_seq)
                .is_some_and(|start| start <= seq)
    }

    /// The same operation runs at completion and after a restart. Generation
    /// checks on both stores protect a replacement even at the same head.
    pub(super) async fn finish_audit_cleanup(
        &self,
        seat: &SeatRt,
        tree: &DisplacedTree,
        seq: u64,
    ) -> bool {
        if !Self::audit_matches(seat, tree, seq) {
            tracing::warn!(task = %tree.task, "invalid audit cleanup identity");
            return false;
        }
        // The first shared completion signal must also identify what this
        // host owes, even if another host immediately ACKs the Review.
        let key = hgl_ai_proto::tree_key(&self.cfg.host, seat.name(), &tree.task, true);
        let marked: hgl_ai_bus::Result<()> = async {
            let _reg = self.registry_lock(&key).await;
            if let Some(record) = self.bus.tree_record(&key).await?
                && record.key() == key
                && DisplacedTree::from(&record) == *tree
                && record.assign_done_seq < Some(seq)
            {
                self.bus.repair_tree_assignment(&record, seq).await?;
            }
            Ok(())
        }
        .await;
        // With no matching registration, persist locally before publishing.
        // A registration alone permits the end write, never local removal.
        let journal = lock(&seat.cleanup).begin_audit(tree, seq);
        if journal.is_err() {
            seat.retry_audit_scan.store(true, Ordering::Relaxed);
            // Repair is a no-op if the registration has been replaced.
            // Verify the surviving proof before relying on it alone.
            let shared = self.bus.tree_record(&key).await;
            if !matches!(&shared, Ok(Some(r)) if r.key() == key
                && DisplacedTree::from(r) == *tree && r.assign_done_seq == Some(seq))
            {
                tracing::warn!(%key, seq, ?journal, ?marked, "cannot persist audit completion");
                return false;
            }
        }
        let completed = self.bus.ended_put(seat.name(), &tree.task, seq).await;
        if journal.is_err() || completed.is_err() {
            tracing::warn!(task = %tree.task, seq, ?marked, ?journal, ?completed, "audit completion pending");
            return false;
        }
        self.retire_audit(seat, tree).await;
        // The journal owns any remaining cleanup. HGL_ENDED outlives the
        // journal and covers a lost acknowledgement after cleanup succeeded.
        true
    }

    async fn retire_audit(&self, seat: &SeatRt, tree: &DisplacedTree) {
        let key = hgl_ai_proto::tree_key(&self.cfg.host, seat.name(), &tree.task, true);
        let result: hgl_ai_bus::Result<()> = async {
            self.roles
                .salvage_generation(self, seat.name(), tree)
                .await?;
            let _reg = self.registry_lock(&key).await;
            self.bus.deregister_generation(&key, tree).await
        }
        .await;
        match result {
            Ok(()) => lock(&seat.cleanup).settle_audit(tree),
            Err(error) => {
                tracing::warn!(task = %tree.task, %error, "audit cleanup remains pending")
            }
        }
    }

    async fn deregister_checkout(
        &self,
        seat: &SeatRt,
        task: &TaskKey,
        review: bool,
        generation: Option<&CheckoutGeneration>,
    ) -> std::result::Result<(), String> {
        // Markerless legacy debts contain no proof authorizing a deletion.
        if let Some(generation) = generation {
            let key = hgl_ai_proto::tree_key(&self.cfg.host, seat.name(), task, review);
            let _reg = self.registry_lock(&key).await;
            self.bus
                .deregister_if(&key, |record| generation.matches(record))
                .await
                .map_err(|e| format!("deregistering {key}: {e}"))?;
        }
        Ok(())
    }

    // Commit the local result before the registry CAS. A sibling can
    // defer the end even when both deletion and deregistration succeed.
    async fn remove_checkout(
        &self,
        seat: &SeatRt,
        task: &TaskKey,
        review: bool,
        dir: &std::path::Path,
        stamp: DeliveryStamp,
        generation: Option<&CheckoutGeneration>,
    ) -> (
        Option<Removed>,
        std::result::Result<(), (FailedStep, String)>,
    ) {
        let removed = match self
            .roles
            .remove(self, seat.name().clone(), task.clone(), review)
            .await
            .and_then(|removed| checked_removal(dir, removed))
        {
            Ok(removed) => removed,
            Err(e) => return (None, Err((FailedStep::Removal, e))),
        };
        if let Some(rm) = &removed
            && let Err(error) = lock(&seat.cleanup).record_local(
                task,
                review,
                stamp,
                local_result(rm, self.roles.work_root()),
            )
        {
            #[cfg(feature = "test-util")]
            self.opts.local_removal_save_failed.notify_one();
            return (
                removed,
                Err((
                    FailedStep::Save,
                    format!("saving local removal before deregistration: {error}"),
                )),
            );
        }
        let result = self
            .deregister_checkout(seat, task, review, generation)
            .await
            .map_err(|e| (FailedStep::Deregister, e));
        (removed, result)
    }

    /// A successor can serve the seat but cannot retire this host's
    /// registration. Under the local lock, finish only proven deletions.
    /// Leave checkout changes and delivery settlement to the lease owner.
    pub(super) async fn reconcile_local_cleanup(&self, seat: &SeatRt) {
        let pending = lock(&seat.cleanup).pending_deregistrations();
        for item in pending {
            let task = item.task();
            let Some(dir) = self.roles.task_dir(seat.name(), &task, item.review) else {
                continue;
            };
            if !matches!(end_target_present(&dir), Ok(false)) {
                continue;
            }
            if let Err(error) = self
                .deregister_checkout(seat, &task, item.review, item.generation.as_ref())
                .await
            {
                tracing::warn!(%task, "retrying local deregistration: {error}");
                continue;
            }
            if let Err(error) = lock(&seat.cleanup).mark_removed(&item) {
                tracing::warn!(%task, "saving local cleanup recovery: {error}");
                return;
            }
        }
        self.flush_cleanup_reports(seat).await;
    }

    /// A crash can leave either an initial removal or a successful retry
    /// between directory deletion and registry CAS. Finish both before
    /// admission can discard a real reassignment against stale evidence.
    pub(super) async fn recover_missing(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        task: &TaskKey,
    ) -> std::result::Result<(), String> {
        // A failed result write can leave only an in-memory receipt.
        // Commit it before admission, redelivery or queued takeover.
        let items = {
            let mut journal = lock(&seat.cleanup);
            journal.flush().map_err(|e| e.to_string())?;
            journal.for_task(task)
        };
        let mut recovered = false;
        for item in items {
            let Some(dir) = self.roles.task_dir(seat.name(), task, item.review) else {
                continue;
            };
            if item.local.is_none() && checkout_present(&dir).map_err(|e| e.to_string())? {
                // The final rmdir can fail after both markers and src are
                // gone. A stale registration must not reject a new Assign.
                if !self.roles.removal_remainder(&dir)
                    || st
                        .running
                        .as_ref()
                        .is_some_and(|r| matches!(&r.target, Target::Tree { task: running, review } if running == task && *review == item.review))
                {
                    continue;
                }
                self.remove_checkout(
                    seat,
                    task,
                    item.review,
                    &dir,
                    item.stamp(),
                    item.generation.as_ref(),
                )
                .await
                .1
                .map_err(|(_, message)| message)?;
            } else {
                self.deregister_checkout(seat, task, item.review, item.generation.as_ref())
                    .await?;
            }
            lock(&seat.cleanup)
                .mark_removed(&item)
                .map_err(|e| e.to_string())?;
            if !item.review {
                self.retire_assignment(seat, st, task, item.stamp()).await;
            }
            recovered = true;
        }
        if recovered {
            self.flush_cleanup_reports(seat).await;
        }
        Ok(())
    }

    /// Try again the removals the seat owes (a failed removal on `landed` or `closed`): each
    /// whose tree no turn uses now. Invalid ordinary removals only retry their report.
    pub(super) async fn retry_cleanup(&self, seat: &Arc<SeatRt>, st: &mut SeatState<B::Delivery>) {
        if let Err(e) = lock(&seat.cleanup).flush() {
            tracing::warn!(seat = %seat.name(), "saving the cleanup journal: {e}");
            return;
        }
        self.flush_cleanup_reports(seat).await;
        let (reports, owed) = {
            let cleanup = lock(&seat.cleanup);
            (cleanup.invalid_reports(), cleanup.list())
        };
        for (task, end) in reports {
            match self.report_invalid_cleanup(seat.name(), &task, end).await {
                Ok(()) => lock(&seat.cleanup).settle_invalid_report(&task, end),
                Err(e) => {
                    tracing::warn!(seq = end.seq, seat = %seat.name(), "reporting a discarded cleanup: {e}")
                }
            }
        }
        for mut o in owed.into_iter().filter(Owed::needs_removal) {
            let task = o.task();
            let target = Target::Tree {
                task: task.clone(),
                review: o.review,
            };
            if st.running.as_ref().is_some_and(|r| r.target == target) {
                continue;
            }
            if let Some(audit) = &o.audit {
                self.finish_audit_cleanup(seat, audit, o.end).await;
                continue;
            }
            // A deferred note may still be a discarded assignment. Keep
            // both the tree and the debt until admission resolves that.
            let uses_tree = |d: &Arc<B::Delivery>| {
                d.note().task().as_ref() == Some(&task)
                    && d.stamp() > o.stamp()
                    && match self.plan(seat, d.note()) {
                        turn::Plan {
                            target: Target::Tree { review, .. },
                            create,
                        } if review == o.review => {
                            create.is_none()
                                || self.roles.existing(seat.name(), &task, o.review).is_some()
                        }
                        _ => false,
                    }
            };
            let Some(dir) = self.roles.task_dir(seat.name(), &task, o.review) else {
                continue;
            };
            match checkout_present(&dir) {
                _ if o.local.is_some() => {}
                Err(_) => continue,
                Ok(false) => {}
                Ok(true) if self.roles.removal_remainder(&dir) => {}
                Ok(true)
                    if st
                        .pending
                        .iter()
                        .chain(st.tick_batch.values())
                        .any(uses_tree) =>
                {
                    lock(&seat.cleanup).settle(&task, o.review);
                    continue;
                }
                Ok(true) if st.deferred.iter().any(|(d, _)| uses_tree(d)) => continue,
                Ok(true) => {
                    // An unreadable marker proves neither retirement nor ownership.
                    let Some(file) = self.roles.read_removal(&dir) else {
                        continue;
                    };
                    let Some(start) = DeliveryStamp::checkout(&file, o.end_stream) else {
                        continue;
                    };
                    if file.seat != *seat.name() || file.task() != task || file.review != o.review {
                        continue;
                    }
                    let generation = CheckoutGeneration::from(&file);
                    if start >= o.stamp()
                        || o.generation
                            .as_ref()
                            .is_some_and(|g| !g.accepts_retry(&generation))
                    {
                        lock(&seat.cleanup).settle(&task, o.review);
                        continue;
                    }
                    if let Some(expected) = &o.expected {
                        let Some(actual) = (if o.review { &file.head } else { &file.branch })
                        else {
                            continue;
                        };
                        if actual != expected {
                            lock(&seat.cleanup).settle(&task, o.review);
                            continue;
                        }
                        if !o.review {
                            match self.roles.checkout_matches(&dir, &file).await {
                                Ok(true) => {}
                                Ok(false) => {
                                    lock(&seat.cleanup).settle(&task, o.review);
                                    continue;
                                }
                                Err(()) => continue,
                            }
                        }
                    }
                    if o.generation.as_ref() != Some(&generation)
                        && let Err(e) = lock(&seat.cleanup).bind_generation(&mut o, generation)
                    {
                        tracing::warn!(%task, "saving cleanup generation: {e}");
                        continue;
                    }
                }
            }
            let (removed, result) = if o.local.is_some() {
                (
                    None,
                    self.deregister_checkout(seat, &task, o.review, o.generation.as_ref())
                        .await
                        .map_err(|e| (FailedStep::Deregister, e)),
                )
            } else {
                self.remove_checkout(
                    seat,
                    &task,
                    o.review,
                    &dir,
                    o.stamp(),
                    o.generation.as_ref(),
                )
                .await
            };
            match result {
                Ok(()) => {
                    if !o.review {
                        self.retire_assignment(seat, st, &task, o.stamp()).await;
                    }
                    let name = self.roles.task_dir_name(&task, o.review);
                    let what = if let Some(rm) = &removed {
                        format!(
                            "removed {name} at try {}, {}",
                            o.tries + 1,
                            local_result(rm, self.roles.work_root())
                        )
                    } else if let Some(details) = &o.local {
                        format!("deregistered previously removed {name}, {details}")
                    } else {
                        "nothing was left to remove".to_string()
                    };
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), %task, "{what}");
                    let reason = if o.error.is_empty() {
                        "previous removal failed".to_owned()
                    } else if o.tries == 0 {
                        o.error.clone()
                    } else {
                        format!("the removal at its end had failed: {}", o.error)
                    };
                    let body = format!(
                        "[bridge] {}/{}: Cleanup: {}#{}: {what} ({reason}).",
                        self.cfg.host,
                        seat.name(),
                        task.repo,
                        task.issue
                    );
                    let receipt = match self
                        .cleanup_receipt(
                            seat.name(),
                            &task,
                            o.recovery_id(&self.cfg.host, seat.name()),
                            body,
                        )
                        .await
                    {
                        Ok(receipt) => receipt,
                        Err(e) => {
                            tracing::warn!(%task, "preparing recovery receipt: {e}");
                            continue;
                        }
                    };
                    if let Err(e) = lock(&seat.cleanup).complete(&o, receipt) {
                        tracing::warn!(seat = %seat.name(), %task, "saving cleanup receipt: {e}");
                        return;
                    }
                    self.flush_cleanup_reports(seat).await;
                }
                Err((step, e)) => {
                    let e = cleanup_diagnostic(&e);
                    tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), %task, "the owed removal failed again: {e}");
                    if let Err(e) = lock(&seat.cleanup).retry_failed(&o, step, &e) {
                        tracing::warn!(%task, "saving retry failure: {e}");
                        continue;
                    }
                    if o.tries == 0 {
                        self.flush_cleanup_reports(seat).await;
                    }
                }
            }
        }
    }

    async fn cleanup_receipt(
        &self,
        seat: &Seat,
        task: &TaskKey,
        id: String,
        body: String,
    ) -> hgl_ai_bus::Result<Receipt> {
        let note = cleanup_note(seat, self.cfg.controller()?, Some(task), &body)?;
        Ok(Receipt {
            task: task.clone(),
            id,
            body: note.body,
            // An unavailable tail only costs a wider lookup on replay.
            position: self.bus.cleanup_position().await.ok(),
        })
    }

    pub(super) async fn flush_cleanup_reports(&self, seat: &SeatRt) {
        let (mut receipts, failures, compact) = {
            let journal = lock(&seat.cleanup);
            (journal.receipts(), journal.failures(), journal.completed())
        };
        for item in failures {
            let task = item.task();
            let name = self.roles.task_dir_name(&task, item.review);
            let failure = match item.failed_step {
                FailedStep::Removal => format!("removal of {name} failed"),
                step => {
                    let details = item
                        .local
                        .as_ref()
                        .map(|s| format!(", {s}"))
                        .unwrap_or_default();
                    let action = if step == FailedStep::Save {
                        "Saving the local result"
                    } else {
                        "Deregistration"
                    };
                    format!("removed {name}{details}. {action} failed")
                }
            };
            let body = format!(
                "[bridge] {}/{}: Cleanup: {}#{}: {failure}. It will be tried again unless reassigned. {}",
                self.cfg.host,
                seat.name(),
                task.repo,
                task.issue,
                item.error
            );
            receipts.push(Receipt {
                task,
                id: item.failure_id(&self.cfg.host, seat.name()),
                position: item.report_bound(),
                body,
            });
        }
        for item in compact {
            let task = item.task();
            let body = format!(
                "[bridge] {}/{}: Cleanup: {}#{}: removal complete for {}{}.",
                self.cfg.host,
                seat.name(),
                task.repo,
                task.issue,
                self.roles.task_dir_name(&task, item.review),
                item.local
                    .as_ref()
                    .map(|details| format!(", {details}"))
                    .unwrap_or_default()
            );
            receipts.push(Receipt {
                task,
                id: item.recovery_id(&self.cfg.host, seat.name()),
                position: item.report_bound(),
                body,
            });
        }
        // Detailed receipts and compact entries live in separate lists.
        // Merge by the original end, keeping equal stamps stable so the
        // initial failure still precedes its recovery.
        receipts.sort_by_cached_key(Receipt::end_stamp);
        for receipt in receipts {
            if let Err(e) = self
                .publish_cleanup(
                    seat.name(),
                    Some(&receipt.task),
                    &receipt.id,
                    receipt.position,
                    &receipt.body,
                    None,
                )
                .await
            {
                tracing::warn!(seat = %seat.name(), "reporting cleanup: {e}");
                return;
            }
            lock(&seat.cleanup).reported(&self.cfg.host, seat.name(), &receipt.id);
        }
    }

    async fn publish_cleanup(
        &self,
        seat: &Seat,
        task: Option<&TaskKey>,
        id: &str,
        position: Option<(i128, u64)>,
        body: &str,
        legacy: Option<(&str, &str)>,
    ) -> hgl_ai_bus::Result<()> {
        let to = self.cfg.controller()?;
        let subject = to.subject();
        let current = match position {
            Some((stream, after)) if self.bus.inbox_stream(seat).await? == stream => Some(after),
            _ => None,
        };
        let from = current.unwrap_or(0).saturating_add(1);
        if self
            .bus
            .retained_note_on(&subject, from, id)
            .await?
            .is_some()
        {
            return Ok(());
        }
        // The pre-upgrade ID omitted the task. Authenticate the original
        // envelope and compare the entire task-specific suffix, including
        // the sequence. A moved seat may have a different host prefix.
        // A debt carried into a replacement stream can have been
        // reported before this stream reached the original sequence.
        // For a live end, `from` still requires a later publication.
        if let Some((old_id, suffix)) = legacy {
            // The deduplication window can expire between two different
            // tasks' reports under this ID. Examine every retained match.
            let mut next = from;
            while let Some(old) = self.bus.retained_note_on(&subject, next, old_id).await? {
                if old.note.kind == Kind::Done
                    && old.note.task().is_none()
                    && old.note.sender == *seat
                    && old.note.recipient == to
                    && let Some((host, text)) = old
                        .note
                        .body
                        .trim_end()
                        .strip_prefix("[bridge] ")
                        .and_then(|s| s.split_once('/'))
                    && hgl_ai_proto::dispatch_hold::check_host(host).is_ok()
                    && text == suffix
                {
                    return Ok(());
                }
                let Some(after) = old.seq.checked_add(1) else {
                    break;
                };
                next = after;
            }
        }
        let note = cleanup_note(seat, to, task, body)?;
        self.bus.send_with_id(&note, id).await?;
        if let Some(event) = hgl_ai_proto::Event::for_note(&note) {
            self.bus.publish_event_best_effort(event).await;
        }
        Ok(())
    }

    async fn report_invalid_cleanup(
        &self,
        seat: &Seat,
        task: &TaskKey,
        stamp: DeliveryStamp,
    ) -> hgl_ai_bus::Result<()> {
        use sha2::{Digest, Sha256};
        let end = stamp.seq;
        let repo_id = hex::encode(Sha256::digest(task.repo.as_bytes()));
        let id = format!(
            "invalid-cleanup/{seat}/{}/{end}/{repo_id}/{}",
            stamp.stream_created, task.issue
        );
        let repo = hgl_ai_proto::redact::single_line(&task.repo, 100);
        let suffix = format!(
            "{seat}: Cleanup: {repo}#{} (seq {end}) dropped because the repository name is invalid.",
            task.issue
        );
        let body = format!("[bridge] {}/{suffix}", self.cfg.host);
        let old = format!("invalid-cleanup/{seat}/{end}");
        // A redacted or truncated legacy body cannot establish task identity.
        let legacy = (repo == task.repo).then_some((old.as_str(), suffix.as_str()));
        let position = (stamp.stream_created != 0).then_some((stamp.stream_created, end));
        self.publish_cleanup(seat, None, &id, position, &body, legacy)
            .await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_removal_result_requires_a_confirmed_absence() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("checkout");
        assert!(checked_removal(&path, None).unwrap().is_none());
        assert!(checked_removal(temp.path(), None).is_err());
        // A non-directory parent gives a metadata error even as root.
        std::fs::write(&path, "file").unwrap();
        let child = path.join("child");
        assert!(checkout_present(&child).is_err());
        assert!(checked_removal(&child, None).is_err());
    }

    #[test]
    fn only_a_missing_or_empty_directory_can_be_ignored_by_an_end() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("checkout");
        assert!(!end_target_present(&dir).unwrap());
        std::fs::create_dir(&dir).unwrap();
        assert!(!end_target_present(&dir).unwrap());
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            assert!(end_target_present(&link).is_err());
        }
        let marker = dir.join("task.json");
        std::fs::write(&marker, "unreadable").unwrap();
        assert!(end_target_present(&dir).unwrap());
        assert!(end_target_present(&marker.join("child")).is_err());
    }

    #[test]
    fn cleanup_bounds_git_errors_and_old_unbounded_receipts() {
        let git = format!("branch deletion failed: {}", "🔥\n".repeat(420_000));
        let error = cleanup_diagnostic(&git);
        assert!(error.starts_with("branch deletion failed"));
        assert!(error.len() <= 1024);
        let note = cleanup_note(
            &Seat::new("w1").unwrap(),
            Seat::new("claude").unwrap(),
            Some(&TaskKey {
                repo: "demo".into(),
                issue: 7,
            }),
            &git,
        )
        .unwrap();
        assert!(note.body.contains("[truncated]"));
        hgl_ai_bus::check_note(&note).unwrap();
    }
}
