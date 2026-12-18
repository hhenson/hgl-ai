//! Retain evidence until the broker confirms ACK or TERM.
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn complete(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    d: &Delivery,
    cancel: &Cancel,
    budget: &StopBudget,
    out: JobOutcome,
    keep: tokio::task::JoinHandle<()>,
    forget: impl FnOnce(),
    snapshot: crate::worktree::ConsumedSnapshot,
) {
    let publisher = Hub {
        bus,
        lane,
        job,
        seq: d.seq,
        cancel,
    };
    let bounded = Duration::from_secs(10);
    let confirmed = deliver(
        &publisher,
        &out,
        budget,
        cancel,
        async |settlement| {
            if let Settlement::Lost(why) = settlement {
                budget
                    .run(receipts::record_loss(bus, lane, job, d, why))
                    .await;
            }
            keep.abort();
        },
        forget,
        |lost| async move {
            if lost {
                hub_settle(budget, bounded, d.term()).await
            } else {
                hub_settle(budget, bounded, d.ack()).await
            }
        },
        || hub_settle(budget, bounded, d.nak(Duration::from_secs(15))),
    )
    .await;
    if !confirmed {
        snapshot.retain();
    } else if matches!(out, JobOutcome::Publish(_) | JobOutcome::Recover) {
        publication_ended(lane, job, d.seq, true);
    }
}

/// Choose the publication and broker actions together. A delivery cannot
/// leave the inbox before its durable work has settled.
#[allow(clippy::too_many_arguments)]
async fn deliver<A, N>(
    publisher: &impl Publisher,
    out: &JobOutcome,
    budget: &StopBudget,
    cancel: &Cancel,
    before_settle: impl AsyncFnOnce(&Settlement),
    forget: impl FnOnce(),
    ack: impl FnOnce(bool) -> A,
    nak: impl FnOnce() -> N,
) -> bool
where
    A: std::future::Future<Output = bool>,
    N: std::future::Future<Output = bool>,
{
    let settlement = match out {
        JobOutcome::Publish(s) => budget.run(publish(publisher, s, cancel)).await,
        JobOutcome::Recover => budget.run(Box::pin(receipts::recover(publisher))).await,
        JobOutcome::Done => Some(Settlement::Ack),
        JobOutcome::Retry => None,
    }
    .unwrap_or(Settlement::Retry);
    let settlement = retire(publisher, budget, settlement).await;
    before_settle(&settlement).await;
    settle(
        !matches!(settlement, Settlement::Retry),
        forget,
        || ack(matches!(settlement, Settlement::Lost(_))),
        nak,
    )
    .await
}

async fn retire(
    publisher: &impl Publisher,
    budget: &StopBudget,
    mut settlement: Settlement,
) -> Settlement {
    if !matches!(settlement, Settlement::Retry) {
        match budget.run(publisher.retire()).await {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                tracing::warn!("retiring staged result of {}: {e}", publisher.job().id);
                if transient(&e) {
                    settlement = Settlement::Retry;
                }
            }
            None => settlement = Settlement::Retry,
        }
    }
    settlement
}

/// End a started job's delivery: `ack` or terminate a settled job, else `nak` it
/// back to the inbox. `forget` stops counting it as this process's (its entry among the
/// running jobs, and the run marker the incoming builder of a handover counts). What a
/// lane counts as accounted for must never include a delivery the hub no longer counts as
/// handed out, or an older job outstanding elsewhere goes unseen ([`held_back`],
/// hgl-ai#1530 r23). An acknowledged delivery leaves the hub's count at once, so it is
/// forgotten first. A returned one stays in that count until it is delivered again, so it
/// is forgotten after, and its run marker keeps its unfinished record from looking
/// orphaned until then. Release saved evidence only on a confirmed ACK or TERM.
pub(super) async fn settle<A, N>(
    terminal: bool,
    forget: impl FnOnce(),
    ack: impl FnOnce() -> A,
    nak: impl FnOnce() -> N,
) -> bool
where
    A: std::future::Future<Output = bool>,
    N: std::future::Future<Output = bool>,
{
    if terminal {
        forget();
        ack().await
    } else {
        nak().await;
        forget();
        false
    }
}

/// A delivery's ack or nak at the hub: given up after `bound`, and once the job is
/// cancelled when its stop budget is spent, whichever comes first, so the wait for the
/// final publication and for this one together are the budget (hgl-ai#1699).
pub(super) async fn hub_settle(
    budget: &StopBudget,
    bound: Duration,
    fut: impl std::future::Future<Output = hgl_ai_bus::Result<()>>,
) -> bool {
    matches!(
        tokio::time::timeout(bound, budget.run(fut)).await,
        Ok(Some(Ok(())))
    )
}

/// The durable boundaries of a single delivery. A fresh publisher may repeat
/// any of these operations after losing a reply.
pub(super) trait Publisher {
    fn job(&self) -> &BuildJob;
    fn sequence(&self) -> u64;
    fn save(&self, s: &Summary) -> (bool, Option<String>);
    fn can_sleep(&self) -> bool;
    async fn completion(&self) -> Result<Option<Summary>, store::StoreError>;
    async fn backup(&self) -> Result<Option<Summary>, store::StoreError>;
    async fn retained(&self, to: &Seat) -> Result<Option<Summary>, store::StoreError>;
    async fn stage(&self, s: &Summary) -> Result<(), store::StoreError>;
    async fn awake(&self) -> bool;
    async fn seal(&self, s: &Summary, saved: bool) -> Result<Option<Summary>, store::StoreError>;
    async fn conclude(&self, key: &str, s: &Summary) -> Result<(), store::StoreError>;
    async fn verdict(&self, s: &Summary) -> Result<bool, store::StoreError>;
    async fn run(&self, s: &Summary) -> Result<bool, store::StoreError>;
    async fn bind_completion(&self, s: &Summary) -> Result<Option<Summary>, store::StoreError>;
    async fn send(&self, seat: &Seat, s: &Summary, relay: bool) -> Result<bool, store::StoreError>;
    async fn retire(&self) -> Result<(), store::StoreError>;
}

pub(super) struct Hub<'a> {
    pub(super) bus: &'a Bus,
    pub(super) lane: &'a Lane,
    pub(super) job: &'a BuildJob,
    pub(super) seq: u64,
    pub(super) cancel: &'a Cancel,
}

/// Decide whether a validated delivery can resume without executing. A
/// backup may precede the seal if the builder lost its wake lease.
pub(super) async fn resume(
    publisher: &impl Publisher,
    run: Option<&Summary>,
    revision: u64,
    replay: bool,
) -> Option<JobOutcome> {
    if run.is_some_and(|s| s.status.is_final()) || (replay && run.is_none() && revision != 0) {
        return Some(JobOutcome::Recover);
    }
    let publishing = replay || run.is_some_and(store::finishing);
    match saved_result(publisher, publishing).await {
        Ok(Some(saved)) => Some(JobOutcome::Publish(Box::new(saved))),
        Ok(None) if !publishing => None,
        _ => Some(JobOutcome::Retry),
    }
}

/// A committed completion takes precedence over a provisional backup.
pub(super) async fn saved_result(
    publisher: &impl Publisher,
    check_backup: bool,
) -> Result<Option<Summary>, store::StoreError> {
    match publisher.completion().await? {
        None if check_backup => publisher.backup().await,
        saved => Ok(saved),
    }
}

impl Publisher for Hub<'_> {
    fn job(&self) -> &BuildJob {
        self.job
    }
    fn sequence(&self) -> u64 {
        self.seq
    }
    fn save(&self, s: &Summary) -> (bool, Option<String>) {
        save_local(self.lane, self.job, s, self.seq)
    }
    fn can_sleep(&self) -> bool {
        self.lane.sleep_grace.is_some()
    }
    async fn completion(&self) -> Result<Option<Summary>, store::StoreError> {
        Ok(
            store::completion_result(self.bus, &self.lane.label, self.job, self.seq)
                .await?
                .map(|(s, _)| s),
        )
    }
    async fn backup(&self) -> Result<Option<Summary>, store::StoreError> {
        store::saved_candidate(self.bus, &self.lane.label, self.job, self.seq).await
    }
    async fn retained(&self, to: &Seat) -> Result<Option<Summary>, store::StoreError> {
        receipts::retained(self.bus, self.lane, self.job, self.seq, to).await
    }
    async fn stage(&self, s: &Summary) -> Result<(), store::StoreError> {
        store::stage_candidate(self.bus, self.job, self.seq, s).await
    }
    async fn awake(&self) -> bool {
        self.lane.await_wake(self.bus, self.cancel).await
    }
    async fn seal(&self, s: &Summary, saved: bool) -> Result<Option<Summary>, store::StoreError> {
        let replacement = Box::pin(store::begin_publication(
            self.bus, self.job, self.seq, s, saved,
        ))
        .await?;
        if let Some(result) = &replacement
            && let Err(e) =
                store::write_builder_final(&self.lane.logs.join(&self.job.id), result, self.seq)
        {
            tracing::warn!("updating the saved result of {}: {e}", s.id);
        }
        Ok(replacement)
    }
    async fn conclude(&self, key: &str, s: &Summary) -> Result<(), store::StoreError> {
        let mut hub = crate::admit::BusHub {
            bus: self.bus,
            show: |_| async {},
        };
        // Only this delivery, unless a handoff fenced it (PC-11, hgl-ai#2354).
        crate::admit::conclude_as(&mut hub, key, s, Some(self.seq)).await
    }
    async fn verdict(&self, s: &Summary) -> Result<bool, store::StoreError> {
        store::verdict_put_claimed(self.bus, self.job, s, None, self.seq).await
    }
    async fn run(&self, s: &Summary) -> Result<bool, store::StoreError> {
        store::run_put_claimed(self.bus, s, self.job, self.seq).await
    }
    async fn bind_completion(&self, s: &Summary) -> Result<Option<Summary>, store::StoreError> {
        store::bind_completion(self.bus, s, self.job, self.seq).await
    }
    async fn send(&self, seat: &Seat, s: &Summary, relay: bool) -> Result<bool, store::StoreError> {
        if !crate::request::owns_delivery(self.bus, self.job, &self.lane.label, self.seq).await? {
            return Ok(false);
        }
        // Protected jobs always use the builder subject, which emits no
        // verdict event. Ordinary relays must suppress that event.
        if relay && !self.job.is_full_suite() {
            store::relay_receipt(
                self.bus,
                &self.lane.inbox,
                seat,
                s,
                self.job.issue,
                self.seq,
            )
            .await?;
        } else {
            store::publish_job_receipt(self.bus, &self.lane.inbox, seat, s, self.job, self.seq)
                .await?;
        }
        Ok(true)
    }
    async fn retire(&self) -> Result<(), store::StoreError> {
        store::retire_candidate(self.bus, self.seq).await
    }
}

fn save_local(lane: &Lane, job: &BuildJob, s: &Summary, seq: u64) -> (bool, Option<String>) {
    let dir = lane.logs.join(&job.id);
    // A queued refusal or a concurrent prune can leave no log directory.
    // Never recreate one with just a summary and no binding to the request.
    let mut saved = false;
    if !dir.exists()
        && let Err(e) = save_request(&dir, job)
    {
        tracing::warn!("saving the request for {}: {e}", job.id);
    } else {
        if let Err(e) = std::fs::write(dir.join(PUBLISHING), seq.to_be_bytes()) {
            tracing::warn!("protecting the result of {}: {e}", job.id);
        }
        if let Err(e) = store::write_builder_final(&dir, s, seq) {
            tracing::warn!("writing {}: {e}", dir.display());
        } else {
            saved = true;
        }
    }
    let admission = crate::admit::bound_lead(&dir, s);
    (saved, admission)
}

#[cfg(feature = "integration-tests")]
pub(super) async fn finish(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    s: &Summary,
    cancel: &Cancel,
    seq: u64,
) -> Settlement {
    publish(
        &Hub {
            bus,
            lane,
            job,
            seq,
            cancel,
        },
        s,
        cancel,
    )
    .await
}

/// A local save failure alone must not discard the in-memory result.
async fn publish(publisher: &impl Publisher, s: &Summary, cancel: &Cancel) -> Settlement {
    // The old Stopped run survives an orphan refusal. Bind the result to the
    // delivery here, including when a retry loaded the refusal from disk.
    let retained = if s.status == BuildStatus::NotRun
        && matches!(s.reason.as_deref(), Some(store::RESTARTED | store::STALE))
    {
        if !publisher.awake().await {
            return Settlement::Retry;
        }
        match publisher.bind_completion(s).await {
            Ok(Some(summary)) => Some(summary),
            Ok(None) => return Settlement::Ack,
            Err(e) => {
                tracing::warn!(id = %s.id, "recording orphan refusal: {e}; retrying");
                return Settlement::Retry;
            }
        }
    } else {
        None
    };
    let s = retained.as_ref().unwrap_or(s);
    let (mut saved, admission) = publisher.save(s);
    let admission = admission.as_deref();
    let can_sleep = publisher.can_sleep();
    let job = publisher.job();
    // The cancellation/recovery CAS already stored the full run. Preserve its steps
    // and timestamps when acknowledging a subsequent delivery.
    let mut run_kept = store::recorded_refusal(s).is_some();
    let mut verdict_kept = job.verdict.is_none();
    // The record this job leads (BUILD-26) gets its result before anyone is told.
    // Only the record the execution that produced `s` led (hgl-ai#1710 r6).
    let mut concluded = admission.is_none();
    let mut to: Vec<_> = std::iter::once(&job.reply_to).chain(&job.notify).collect();
    let mut refused = Vec::new();
    let mut pause = Duration::ZERO;
    let mut sealed = run_kept;
    let mut resolved = None;
    loop {
        if !pause.is_zero() {
            let (tx, mut rx) = watch::channel(false);
            let _hook = cancel.hook(move || {
                let _ = tx.send(true);
            });
            tokio::select! {
                _ = rx.changed() => return Settlement::Retry,
                _ = tokio::time::sleep(pause) => {}
            }
        }
        pause = (pause * 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
        // Expiry can make the wake check fail permanently. Save the steps
        // before that wait, even when this incarnation can no longer publish.
        // Redelivery rechecks ownership and applies any stop to the backup.
        if !saved && !sealed && can_sleep {
            match publisher.stage(s).await {
                Ok(()) => saved = true,
                Err(e) if transient(&e) => {
                    tracing::warn!("staging {} before wake: {e}; retrying", s.id);
                    continue;
                }
                Err(e) => return Settlement::Lost(format!("staging result before wake: {e}")),
            }
        }
        // The verdict before the final run: a requester that sees the run ended finds its
        // verdict written (or refused).
        if !publisher.awake().await {
            return Settlement::Retry;
        }
        if !sealed {
            match publisher.seal(s, saved).await {
                Ok(replacement) => {
                    resolved = replacement;
                    sealed = true;
                }
                Err(e) if transient(&e) => {
                    tracing::warn!("checking the stop request of {}: {e}; retrying", s.id);
                    continue;
                }
                Err(e) => return Settlement::Lost(format!("checking stop request: {e}")),
            }
        }
        let s = resolved.as_ref().unwrap_or(s);
        if let Some(key) = admission.filter(|_| !concluded) {
            match publisher.conclude(key, s).await {
                Ok(()) => concluded = true,
                Err(e) if transient(&e) => {
                    tracing::warn!("recording the admission of {}: {e}; retrying", s.id)
                }
                Err(e) => {
                    tracing::warn!("recording the admission of {}: {e}; not retried", s.id);
                    concluded = true;
                }
            }
        }
        if !verdict_kept {
            match publisher.verdict(s).await {
                Ok(true) => verdict_kept = true,
                Ok(false) => {
                    tracing::info!("{}: a later gate build holds the verdict", s.id);
                    verdict_kept = true;
                }
                Err(e) if transient(&e) => {
                    tracing::warn!("writing the verdict of {}: {e}; retrying", s.id)
                }
                Err(e) => {
                    tracing::error!("writing the verdict of {}: {e}; not retried", s.id);
                    verdict_kept = true;
                }
            }
        }
        // Once the final run commits, a restart may only recover receipts.
        // Finish the leader's admission while redelivery can still retry it.
        if !run_kept && verdict_kept && concluded {
            match publisher.run(s).await {
                Ok(true) => run_kept = true,
                Ok(false) => return Settlement::Ack,
                Err(e) if transient(&e) => tracing::warn!("writing run {}: {e}; retrying", s.id),
                // A refusal or a malformed value stays so: not retried.
                Err(e) => {
                    tracing::warn!("writing run {}: {e}", s.id);
                    return Settlement::Lost("run publication refused".into());
                }
            }
        }
        if run_kept && verdict_kept && concluded {
            // Keep the in-memory result through transport outages. A permanent
            // refusal applies only to its recipient; finish the other sends.
            let mut left = Vec::new();
            for seat in to {
                match publisher.send(seat, s, false).await {
                    Ok(false) => return Settlement::Ack,
                    Ok(true) => {}
                    Err(e) if transient(&e) => {
                        tracing::warn!("sending the receipt of {} to {seat}: {e}; retrying", s.id);
                        left.push(seat);
                    }
                    Err(e) => {
                        tracing::warn!("sending the receipt of {} to {seat}: {e}", s.id);
                        refused.push(seat.as_str());
                    }
                }
            }
            if left.is_empty() {
                return if refused.is_empty() {
                    Settlement::Ack
                } else {
                    Settlement::Lost(format!("receipt for {} failed", refused.join(", ")))
                };
            }
            to = left;
        }
    }
}

/// Both the maintenance pass and the claim check can encounter a displaced
/// delivery. Retire its backup before the last chance to redeliver disappears.
/// Only a confirmed ACK lets the queue forget the credit and the log marker.
pub(super) async fn displaced(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    d: &Delivery,
) -> Result<bool, store::StoreError> {
    store::retire_candidate(bus, d.seq).await.inspect_err(|e| {
        tracing::warn!("retiring displaced result of {}: {e}", job.id);
    })?;
    let confirmed = d.ack().await.is_ok();
    if confirmed {
        publication_ended(lane, job, d.seq, false);
    }
    Ok(confirmed)
}

/// The hub confirmed ACK or TERM. We had to release the run before sending
/// that signal, so exclude a new writer and leave a later delivery's marker
/// alone. Before claiming the job we can only retire an exact match. After
/// a claim, also handle failed writes and older builders' empty markers.
fn publication_ended(lane: &Lane, job: &BuildJob, seq: u64, claimed: bool) {
    let dir = lane.logs.join(&job.id);
    if !dir.is_dir() {
        return;
    }
    let Ok(Some(idle)) = lane.runs.try_idle(&job.id) else {
        return;
    };
    let marker = dir.join(PUBLISHING);
    match std::fs::read(&marker) {
        Ok(owner) if owner == seq.to_be_bytes() || (claimed && owner.is_empty()) => {}
        Err(e) if claimed && (e.kind() == std::io::ErrorKind::NotFound || marker.is_dir()) => {}
        _ => return,
    }
    if dir.join(store::SUMMARY_FILE).is_file() {
        let _ = std::fs::remove_file(marker);
    } else {
        // Rename needs no new inode on a full disk. If even the marker
        // failed, try to leave the same evidence once the hub has settled.
        let ended = dir.join(PUBLISHED);
        let marked = if marker.is_file() {
            std::fs::rename(marker, ended)
        } else {
            std::fs::write(ended, b"")
        };
        if let Err(e) = marked {
            tracing::warn!("marking the logs of {} for retention: {e}", job.id);
        }
    }
    drop(idle);
    prune_logs(&lane.logs, LOGS_KEPT);
}

#[cfg(test)]
mod tests;
