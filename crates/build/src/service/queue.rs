//! One durable inbox. Queue transitions have no access to the lease or heartbeat.
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Active {
    pub(super) running: Arc<Mutex<BTreeMap<String, (Cancel, u64)>>>,
    pub(super) jobs: tokio::task::JoinSet<()>,
}

pub(super) struct Queue {
    bus: Arc<Bus>,
    lane: Arc<Lane>,
    settings: Settings,
    inbox: hgl_ai_bus::Inbox,
    held: BTreeMap<u64, Held>,
    starting: Starting,
    returned: BTreeSet<u64>,
    returned_max: usize,
    idle: Arc<Notify>,
}

impl Queue {
    pub(super) async fn open(
        bus: Arc<Bus>,
        lane: Arc<Lane>,
        settings: Settings,
    ) -> Result<Self, ServiceError> {
        // The most jobs this inbox hands out unacknowledged: what the lane holds, what its
        // slots run and a fixed allowance for jobs handed back or held elsewhere (hgl-ai#1530).
        // Set on the durable in place; pending jobs and the ack floor are kept.
        let cap = lane.held_max.load(Ordering::SeqCst) + lane.slots as usize + RECOVERY_ALLOWANCE;
        let options = hgl_ai_bus::InboxOptions {
            max_ack_pending: Some(i64::try_from(cap).unwrap_or(i64::MAX)),
            ..Default::default()
        };

        let inbox = bus.inbox_with(&lane.inbox, options).await?;
        // Jobs handed back at the held limit, by stream sequence, until pulled again or aged
        // out of the stream: still this lane's to account for, not older jobs elsewhere
        // (hgl-ai#1530 r23). Each is one the hub counts as handed out, so there are never more
        // than the cap, or than the durable had handed out when it opened where a former
        // setting allowed more: above the cap the hub hands out nothing new, so that excess
        // only shrinks. Remembering fewer would leave an inherited excess unaccounted for, and
        // the oldest job could never be shown to be the oldest (hgl-ai#1530 r23, Forge 7770).

        let returned_max = cap.max(usize::try_from(inbox.opened_pending()).unwrap_or(usize::MAX));
        Ok(Self {
            bus,
            lane,
            settings,
            inbox,
            returned_max,
            held: BTreeMap::new(),
            starting: Starting::new(),
            returned: BTreeSet::new(),
            idle: Arc::new(Notify::new()),
        })
    }

    pub(super) async fn run(
        mut self,
        active: &mut Active,
        mut shutdown: watch::Receiver<bool>,
        mut drain: watch::Receiver<bool>,
        mut snapshot_sweeps: mpsc::Receiver<()>,
    ) {
        let lane = self.lane.clone();
        let mut draining = lane.outgoing().is_some();
        let mut next_handover_check = tokio::time::Instant::now();
        let mut awaiting_probe = lane.admission.dedupe && !self.settings.toolchains.is_empty();
        let mut kept_at = tokio::time::Instant::now();
        let mut sweep = crate::worktree::Sweep::default();

        while !*shutdown.borrow() && !*drain.borrow() {
            while active.jobs.try_join_next().is_some() {}
            self.sweep(&mut sweep, &mut snapshot_sweeps, active);
            lane.refresh_outgoing(false);
            // With the outgoing builder's running builds: `concurrency` for both processes. The
            // pools count peers through the ledger (hgl-ai#1530). Profiled
            // lanes also wait for the outgoing builder to drain.
            // Drain pauses starts, but still records deliveries in the bounded queue.
            // Retirement, sleep and process handover give the deliveries back.
            let accepting = lane.gate() != Gate::Retired && lane.power_awake.load(Ordering::SeqCst);
            if !accepting {
                release(&mut self.held).await;
            }
            let step_pause = lane.step_pause();
            let paused_for_steps = step_pause.is_some();
            let mut waiting = step_pause.or_else(|| lane.waiting_for());
            // A final delivery may already be acknowledged. Settle it through
            // the normal claim path before using the pending count for new work.
            let replay = self
                .held
                .iter()
                .find_map(|(&seq, h)| h.replay.then_some(seq));
            // An older job outstanding elsewhere comes back only through a pull: the lane pulls
            // for it even with its queue full (hgl-ai#1530 r23).
            let mut older_elsewhere = false;
            if waiting.is_none() && !self.held.is_empty() && replay.is_none() {
                let running = || {
                    let running = active.running.lock().unwrap_or_else(|e| e.into_inner());
                    running.values().map(|(_, seq)| *seq).collect()
                };
                let own = Own {
                    held: self.held.keys().copied().collect(),
                    running,
                };
                waiting =
                    match held_back(&mut self.inbox, &lane.runs, own, &mut self.returned).await {
                        Ok(why) => why,
                        Err(why) => {
                            tracing::warn!(builder = %lane.label, "{why}");
                            Some("cannot account for the jobs outstanding in its inbox".into())
                        }
                    };
                older_elsewhere = waiting.is_some();
            }
            let held_max = lane.held_max.load(Ordering::SeqCst);
            // An incoming builder can pull the old queue before its first tool
            // probe, or hit a retryable hub read timeout during submission. Reconsider
            // those deliveries once the lane is identifiable, bounding retries so a
            // persistent failure never blocks later jobs.
            if tools_known(&lane.record(), &self.settings) {
                let first_probe = std::mem::take(&mut awaiting_probe);
                for h in self.held.values_mut().filter(|h| {
                    !h.replay
                        && (h.submission.pending() || (first_probe && h.submission.key.is_none()))
                }) {
                    let retries_left = if h.submission.pending() {
                        h.submission.retries_left - 1
                    } else {
                        SUBMIT_RETRIES
                    };
                    h.submission = submit(
                        &self.bus,
                        &lane,
                        &self.settings,
                        &h.job,
                        &self.starting,
                        h.d.seq,
                        retries_left,
                    )
                    .await;
                }
            }
            // A predecessor can register its slot before its admission CAS.
            // Check through its last release, including a quick terminal result.
            if draining {
                draining = lane.outgoing().is_some();
                if !draining || tokio::time::Instant::now() >= next_handover_check {
                    recheck_handover(&self.bus, &mut self.held).await;
                    next_handover_check = tokio::time::Instant::now() + Duration::from_millis(500);
                }
            }
            let paused = paused_for_steps || lane.gate() != Gate::Active;
            let order = held_order(&self.held);
            let places = places(&self.held, &order, paused);
            lane.set_waiting(
                places.iter().map(|p| p.1).max().unwrap_or_default() as usize,
                waiting.as_deref(),
            );
            let next = order
                .iter()
                .find(|&&seq| self.held[&seq].submission.share.is_some())
                .or_else(|| {
                    replay
                        .as_ref()
                        .or(order.first())
                        .filter(|&&seq| waiting.is_none() && !self.held[&seq].submission.pending())
                })
                .filter(|_| !paused);
            // A submission can see a drain before the next heartbeat, even while
            // this lane is in a pull. Check before starting, including subscribers.
            if next.is_some() && !Box::pin(can_start(&self.bus, &lane)).await {
                continue;
            }

            if let Some(job) = next.and_then(|seq| self.held.remove(seq)) {
                lane.note_admission_pass();
                self.dispatch(job, active).await;
                continue;
            }
            if let Some(why) = &waiting {
                record_queued(&self.bus, &lane, &mut self.held, &places, why).await;
            }
            lane.note_admission_pass();
            let due = kept_at.elapsed() >= KEEPALIVE;
            #[cfg(feature = "integration-tests")]
            let due =
                due || (!self.held.is_empty() && lane.renew_held.swap(false, Ordering::SeqCst));
            if !self.held.is_empty() && due {
                self.renew().await;
                kept_at = tokio::time::Instant::now();
            }
            if !accepting || (self.held.len() >= held_max && !older_elsewhere) {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = self.idle.notified() => {}
                    _ = shutdown.changed() => {}
                    () = fired(&mut drain) => {}
                }
                continue;
            }

            self.pull(held_max, waiting.is_none()).await;
        }
        drop(sweep);
        // Jobs accepted and not started go back to the inbox, for the incoming builder of a
        // handover or this one when it runs again.
        release(&mut self.held).await;
        #[cfg(feature = "integration-tests")]
        if *drain.borrow() {
            lane.observed.send_modify(|e| e.drained = true);
        }
    }

    fn sweep(
        &self,
        sweep: &mut crate::worktree::Sweep,
        snapshot_sweeps: &mut mpsc::Receiver<()>,
        active: &Active,
    ) {
        let Self {
            bus, lane, held, ..
        } = self;
        if snapshot_sweeps.try_recv().is_ok()
            && let Some(root) = &lane.snapshot_root
        {
            sweep.start(crate::worktree::expired(
                bus.clone(),
                root.clone(),
                lane.inbox.clone(),
                std::time::SystemTime::now(),
            ));
        }
        // A delivery may have become local while the scan was in flight.
        if let Some(expired) = sweep.completed()
            && !expired.is_empty()
            && let Ok(other) = lane.runs.others()
        {
            let mut keep: BTreeSet<_> = other.runs.into_keys().collect();
            keep.extend(held.values().map(|h| h.job.id.clone()));
            keep.extend(
                active
                    .running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .keys()
                    .cloned(),
            );
            for bundle in expired {
                bundle.remove_unclaimed(&keep);
            }
            #[cfg(feature = "integration-tests")]
            lane.observed.send_modify(|e| e.swept = true);
        }
    }

    async fn renew(&mut self) {
        let Self {
            bus, lane, held, ..
        } = self;
        let by = tokio::time::Instant::now() + HUB_SIGNALS;
        for h in held.values() {
            let _ = tokio::time::timeout_at(by, h.d.in_progress()).await;
        }
        // A full or drained lane may not reach the claim check for
        // a long time. Release retired deliveries within this same
        // maintenance budget so they stop occupying inbox credit.
        let mut retired = Vec::new();
        for (&seq, h) in held.iter_mut() {
            if !crate::request::automatic(&h.job.id, h.d.msg_id.as_deref()) {
                continue;
            }
            let owner = crate::request::owns_delivery(bus, &h.job, &lane.label, seq);
            match tokio::time::timeout_at(by, owner).await {
                Ok(Ok(false)) => {
                    // Keep accounting for a renewed delivery until
                    // the broker confirms it has left the inbox.
                    let displaced = publication::displaced(bus, lane, &h.job, &h.d);
                    if let Ok(Ok(true)) = tokio::time::timeout_at(by, displaced).await {
                        retired.push(seq);
                    } else {
                        // The ACK may have landed without a reply.
                        // Settle it before counting pending credit.
                        h.replay = true;
                    }
                }
                Err(_) => break,
                _ => {}
            }
        }
        for seq in retired {
            held.remove(&seq);
        }
    }

    async fn pull(&mut self, held_max: usize, ready: bool) {
        let Self {
            bus,
            lane,
            settings,
            held,
            starting,
            inbox,
            returned,
            returned_max,
            ..
        } = self;
        // Wait long only with nothing to start or show; otherwise look again soon.
        let wait = if held.is_empty() && ready {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(500)
        };
        // Never cancelled here, by a shutdown, a drain or a timeout: a pull dropped after
        // the hub sent its job would hide that job from every builder until `ack_wait`
        // ends. The read bounds itself and hands back what it took (hgl-ai#1530).
        let got = inbox
            .fetch(held_max.saturating_sub(held.len()).max(1), wait)
            .await;
        let deliveries = match got {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(builder = %lane.label, "reading the inbox: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                return;
            }
        };
        for d in deliveries {
            #[cfg(feature = "integration-tests")]
            lane.observed.send_modify(|e| e.deliveries.push(d.seq));
            returned.remove(&d.seq);
            if let Some(job) = accept(bus, lane, settings, &d).await {
                let Some(replay) = Box::pin(replay_only(bus, lane, &job, &d)).await else {
                    let _ = d.nak(Duration::from_secs(15)).await;
                    continue;
                };
                let submission = if replay {
                    Submission::default()
                } else {
                    submit(bus, lane, settings, &job, starting, d.seq, SUBMIT_RETRIES).await
                };
                // A redelivery of a held job replaces it: the newer delivery is live.
                held.insert(
                    d.seq,
                    Held {
                        d,
                        job,
                        replay,
                        submission,
                        shown: None,
                    },
                );
            }
            // Make room for an older job or a replay at capacity. A replay
            // must never leave credit in the handed-back set.
            if held.len() > held_max
                && let Some(seq) = held
                    .iter()
                    .rev()
                    .find_map(|(&seq, h)| (!h.replay).then_some(seq))
            {
                let newest = held.remove(&seq).expect("held job");
                let delay = *lane.return_delay.lock().unwrap_or_else(|e| e.into_inner());
                let back = newest.d.nak(delay);
                let _ = tokio::time::timeout(HUB_SIGNALS, back).await;
                returned.insert(seq);
                // Never more than the hub can have handed out: one forgotten counts as
                // an older job elsewhere (the lane waits) until it is pulled again.
                while returned.len() > *returned_max {
                    returned.pop_last();
                }
            }
            let mut high = lane.high_water.lock().unwrap_or_else(|e| e.into_inner());
            *high = (high.0.max(held.len()), high.1.max(returned.len()));
            #[cfg(feature = "integration-tests")]
            lane.observed.send_modify(|e| {
                e.high_water = *high;
            });
        }
    }

    async fn dispatch(&mut self, delivery: Held, active: &mut Active) {
        let Self {
            bus,
            lane,
            settings,
            held,
            starting,
            idle,
            ..
        } = self;
        let Active { running, jobs } = active;
        let Held {
            d,
            job,
            replay,
            mut submission,
            ..
        } = delivery;
        let required_delivery = match crate::request::movement(bus, &job.id).await {
            Ok(Some(m)) if !m.owns_delivery(&job, &lane.label, d.seq) => {
                if publication::displaced(bus, lane, &job, &d).await.is_err() {
                    let _ = d.nak(Duration::from_secs(5)).await;
                }
                return;
            }
            Err(_) => {
                let _ = d.nak(Duration::from_secs(5)).await;
                return;
            }
            Ok(m) => m.map(|_| d.seq),
        };
        let claim = match claim(lane, &job, required_delivery, replay) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(builder = %lane.label, seq = d.seq, from = %d.note.sender, "terminating a build job: {e}");
                let _ = d.term().await;
                return;
            }
        };
        let cancel = Cancel::default();
        // Stream sequences start at one. A replay still occupies its slot,
        // but zero is below every retention floor, here and across handover.
        let credit = if replay { 0 } else { d.seq };
        let occupied = {
            let mut jobs = running.lock().unwrap_or_else(|e| e.into_inner());
            match jobs.entry(job.id.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((cancel.clone(), credit));
                    false
                }
                std::collections::btree_map::Entry::Occupied(_) => true,
            }
        };
        if occupied {
            let _ = d.nak(Duration::from_secs(15)).await;
            return;
        }
        // Held on this host's disk while it runs: an incoming builder leaves it alone.
        let run = match lane
            .runs
            .register_job(&job.id, credit, submission.share.is_some())
        {
            Ok(r) => Arc::new(Mutex::new(r)),
            Err(e) => {
                tracing::warn!(builder = %lane.label, "registering build {}: {e}", job.id);
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job.id);
                let _ = d.nak(Duration::from_secs(15)).await;
                return;
            }
        };
        if lane.sleep_grace.is_some() {
            lane.active_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ActiveBuild {
                    seq: d.seq,
                    job: job.clone(),
                });
            if !lane.awake(bus).await {
                lane.active_jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|j| j.seq != d.seq);
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job.id);
                drop(run);
                let _ = d.nak(Duration::from_secs(5)).await;
                return;
            }
        }
        let uses_slot = submission.share.is_none();
        if uses_slot {
            lane.busy.fetch_add(1, Ordering::SeqCst);
            #[cfg(feature = "integration-tests")]
            lane.first_dispatch.get_or_init(|| job.id.clone());
            #[cfg(feature = "integration-tests")]
            lane.observed
                .send_modify(|e| e.dispatched.push(job.id.clone()));
            if let Some(key) = &submission.key {
                starting.retain(|_, rx| rx.has_changed().is_ok());
                let (tx, rx) = watch::channel(job.id.clone());
                submission.starting = Some(tx);
                for h in held.values_mut() {
                    if h.submission.key.as_ref() == Some(key) && h.submission.share.is_none() {
                        h.submission.share = Some(Share::Starting(rx.clone()));
                    }
                }
                // Gates of the same head wait on its result (hgl-ai#2354).
                observe_starting(held.values_mut().map(|h| &mut h.submission), key, &rx);
                starting.insert(key.clone(), rx);
            }
        }
        let (bus, lane, settings, running, idle) = (
            bus.clone(),
            lane.clone(),
            settings.clone(),
            running.clone(),
            idle.clone(),
        );
        jobs.spawn(async move {
            let snapshot =
                crate::worktree::ConsumedSnapshot::of(lane.snapshot_root.as_deref(), &job);
            let d = Arc::new(d);
            let (renew, mut early) = mpsc::channel::<tokio::sync::oneshot::Sender<()>>(1);
            let keep = {
                let d = d.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep(KEEPALIVE) => {}
                            // A lost run subscription needs a fresh reader
                            // sooner than the normal one-minute renewal.
                            Some(resume) = early.recv() => {
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                let _ = resume.send(());
                            }
                        }
                        let _ = d.in_progress().await;
                    }
                })
            };
            // The job's hub writes after a cancellation share one budget, from the
            // cancellation, to the last: the wake renewals, the claim, the verdict's, the
            // forwarder's, the requeue and the final publication. Registered before the
            // first of them.
            let budget = StopBudget::new(&cancel);
            // A redelivered job that ended before (its receipt not yet published):
            // publish that result, build nothing again.
            let out = match claim {
                Claim::Saved(s) => JobOutcome::Publish(s),
                Claim::Run => {
                    let _owner_guard = lane.owner_gate.clone().read_owned().await;
                    if lane.promoting.load(Ordering::SeqCst) || lane.gate() != Gate::Active {
                        JobOutcome::Retry
                    } else {
                        let at = d.note.created_at.clone();
                        Box::pin(run_job(
                            &bus,
                            &lane,
                            &settings,
                            &job,
                            &d.note.sender,
                            &cancel,
                            &budget,
                            d.seq,
                            replay,
                            required_delivery.is_some(),
                            &run,
                            &at,
                            &renew,
                            &mut submission,
                        ))
                        .await
                    }
                }
            };
            let forget = || {
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job.id);
                drop(run);
            };

            publication::complete(
                &bus, &lane, &job, &d, &cancel, &budget, out, keep, forget, snapshot,
            )
            .await;
            lane.active_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|j| j.seq != d.seq);
            if uses_slot {
                lane.busy.fetch_sub(1, Ordering::SeqCst);
            }
            idle.notify_one();
        });
    }
}
