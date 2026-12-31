//! The `usage` hub service: consumes `evt.bridge.account.v1` and its own
//! `evt.usage.override`, serves `req.usage.override` (`rewrite`), and keeps
//! `doc.usage.account.<runtime>.<account>`. Counts `evt.roles.run.v2` by the bindings of
//! `evt.bridge.seat.v1` and states `evt.usage.cost.v1` ([`crate::task`]). Keeps
//! `doc.usage.seat.control.<name>` from those runs and `evt.bridge.turn`, v2 and v3
//! ([`crate::seat`]), publishes `evt.usage.spent.v1` on allowance-spent turns
//! ([`crate::spent`]), folds `doc.usage.cost.<repo>.<pr>` per pull request from turns,
//! runs, receipts, escaped defects, landings, and forge PR events ([`crate::cost`]), and
//! folds `doc.usage.model.<account>.<model>` and `doc.usage.host.<host>` from EVT
//! ([`crate::rollup`]).

use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use hgl_ai_kit::{
    Changed, Ctx, Handled, Hub, HubError, Message, Override, Revision, Running, Service, Unit,
    WayOutcome, hub,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::cost;
use crate::fold::{
    AccountReading, FoldOutcome, advance_override_place, apply_rewrite, fold_reading,
    parse_override_item,
};
use crate::record::{UsageBucket, rewrite_doc_name, usage_doc_name};
use crate::rollup;
use crate::schema;
use crate::seat;
use crate::spent;
use crate::store;
use crate::task;
use crate::way::{NO_RECORD, REWRITE as REWRITE_WAY};

/// Idempotency and crash-recovery journal for a `rewrite` override (`doc.usage.rewrite.<id>`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum RewriteJournal {
    Pending {
        target: String,
        request_id: String,
        buckets: Vec<UsageBucket>,
        before_rev: u64,
        before: Value,
        after: Value,
    },
    Done {
        changed: Changed,
    },
    Refused {
        reason: String,
    },
}

/// The usage service over `hgl_ai_kit::Hub`. One instance does one thing at a time; what
/// another one writes meanwhile is met by revision (hgl-ai#7296).
pub struct UsageService {
    write_lock: Mutex<()>,
    /// How many days `doc.usage.seat` shows.
    seat_days: NonZeroUsize,
}

impl Default for UsageService {
    fn default() -> Self {
        Self::with_seat_days(seat::DAYS)
    }
}

/// [`start_with`] the days of [`seat::DAYS`].
pub async fn start(hub: Arc<dyn Hub>) -> hub::Result<Running> {
    start_with(hub, seat::DAYS).await
}

/// Start the `usage` service on `hub`, settling any pending rewrite journals first so no
/// subsequent reading or rewrite can erase their recovery evidence, and counting the runs
/// and turns from before usage first read them.
pub async fn start_with(hub: Arc<dyn Hub>, seat_days: NonZeroUsize) -> hub::Result<Running> {
    let svc = UsageService::with_seat_days(seat_days);
    let ready = async {
        svc.settle_all_pending(hub.as_ref()).await?;
        cost::settle_pending(hub.as_ref()).await?;
        task::count_history(hub.as_ref()).await?;
        seat::count_history(hub.as_ref(), seat_days).await?;
        cost::count_history(hub.as_ref()).await?;
        rollup::count_history(hub.as_ref()).await
    };
    if let Err(err) = ready.await {
        return Err(match err.downcast::<HubError>() {
            Ok(hub_err) => hub_err,
            Err(other) => HubError::Invalid(other.to_string()),
        });
    }
    Service::new("usage", env!("CARGO_PKG_VERSION"), hub)
        .consume(&[
            "evt.bridge.account",
            "evt.usage.override",
            task::RUN,
            task::SEAT,
            seat::TURN,
            cost::RECEIPT,
            cost::ESCAPED,
            cost::LANDED,
            cost::PR,
            rollup::ISSUE,
        ])
        .ways(&[REWRITE_WAY])
        .start(svc)
        .await
}

fn is_retryable(err: &HubError) -> bool {
    matches!(
        err,
        HubError::Conflict { .. } | HubError::Unreachable { .. }
    )
}

async fn read_journal_opt(
    hub: &dyn Hub,
    key: &str,
    retry_hub: bool,
) -> Result<Option<(Revision, RewriteJournal)>> {
    loop {
        match hub.doc_get(key).await {
            Ok(Some(doc)) => {
                let journal =
                    serde_json::from_value(doc.value).with_context(|| format!("reading {key}"))?;
                return Ok(Some((doc.revision, journal)));
            }
            Ok(None) => return Ok(None),
            Err(e) if retry_hub && is_retryable(&e) => {
                tokio::task::yield_now().await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

async fn read_journal(
    hub: &dyn Hub,
    key: &str,
    retry_hub: bool,
) -> Result<(Revision, RewriteJournal)> {
    read_journal_opt(hub, key, retry_hub)
        .await?
        .with_context(|| format!("journal {key} disappeared"))
}

impl UsageService {
    pub fn with_seat_days(seat_days: NonZeroUsize) -> Self {
        Self {
            write_lock: Mutex::default(),
            seat_days,
        }
    }

    async fn settle_all_pending(&self, hub: &dyn Hub) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        self.settle_pending(hub, None).await
    }

    /// Settle pending rewrite journals (all, or those for `target`). Caller holds `write_lock`.
    /// Unreadable journals are logged and passed over so one bad entry cannot stall other accounts.
    async fn settle_pending(&self, hub: &dyn Hub, target_filter: Option<&str>) -> Result<()> {
        for key in hub.doc_keys(store::REWRITE_PREFIX).await? {
            let Some(doc) = hub.doc_get(&key).await? else {
                continue;
            };
            let Ok(journal) = serde_json::from_value::<RewriteJournal>(doc.value) else {
                tracing::warn!(key, "skipping an unreadable rewrite journal");
                continue;
            };
            if let RewriteJournal::Pending { ref target, .. } = journal
                && target_filter.is_none_or(|wanted| wanted == target)
            {
                self.finish_journal(hub, &key, doc.revision, journal, false)
                    .await?;
            }
        }
        Ok(())
    }

    async fn handle_account(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        let reading = match AccountReading::of(msg) {
            Ok(Some(reading)) => reading,
            Ok(None) => return Handled::Done,
            Err(why) => return Handled::Refused(why),
        };
        let _guard = self.write_lock.lock().await;
        match self.apply_reading(hub, &reading, msg.place.seq).await {
            Ok(handled) => handled,
            Err(e) => Handled::Stuck(format!("{e:#}")),
        }
    }

    async fn apply_reading(
        &self,
        hub: &dyn Hub,
        reading: &AccountReading,
        place: u64,
    ) -> Result<Handled> {
        let name = usage_doc_name(reading.runtime, &reading.account);
        self.settle_pending(hub, Some(&name)).await?;
        let (outcome, written_record) = loop {
            let current = store::load_record(hub, &name).await?;
            // Another instance can have made a rewrite since and stopped before its journal
            // says so. This reading may end its hold, the only other sign that it was made
            // (hgl-ai#7296).
            if current.as_ref().is_some_and(|(r, _)| r.operator.is_some()) {
                self.settle_pending(hub, Some(&name)).await?;
            }
            let forgotten = store::read_forgotten_for(hub, &reading.account).await?;
            let is_prev_forgotten = current
                .as_ref()
                .is_some_and(|(r, _)| store::is_record_forgotten(r, &forgotten));
            let fold_prev = current
                .as_ref()
                .and_then(|(r, _)| (!is_prev_forgotten).then_some(r));
            let label = store::read_label(hub, &reading.account).await?;
            let folded = match fold_reading(fold_prev, reading, place, label) {
                Ok(outcome) => outcome,
                Err(e) => return Ok(Handled::Refused(e.to_string())),
            };
            let folded = match (&current, is_prev_forgotten) {
                (Some((r, _)), true) if place <= r.place => FoldOutcome::Ignored,
                _ => folded,
            };
            match folded {
                FoldOutcome::Write(next) => {
                    let val = serde_json::to_value(&*next)?;
                    let res = match current {
                        None => hub.doc_create(&name, val).await,
                        Some((_, rev)) => hub.doc_update(&name, val, rev).await,
                    };
                    match res {
                        Ok(_) => break (FoldOutcome::Redelivered, Some(*next)),
                        Err(HubError::Conflict { .. }) => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
                other => break (other, fold_prev.cloned()),
            }
        };
        if matches!(outcome, FoldOutcome::Redelivered)
            && let Some(rec) = written_record.as_ref()
        {
            store::refresh_label(hub, rec).await?;
            store::supersede(hub, rec).await?;
        }
        Ok(Handled::Done)
    }

    async fn handle_task(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        let (task, change) = match task::read(msg) {
            Ok(Some(read)) => read,
            Ok(None) => return Handled::Done,
            Err(why) => return Handled::Refused(why),
        };
        // Held to the event's end, so that no older figure is stated after a newer one.
        let _guard = self.write_lock.lock().await;
        match task::count(hub, &task, &change, &msg.env.id).await {
            Ok(Ok(())) => Handled::Done,
            Ok(Err(why)) => Handled::Refused(why),
            Err(e) => Handled::Stuck(format!("{e:#}")),
        }
    }

    /// A control seat's run or turn. It adds nothing where it is another's.
    async fn handle_seat(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        let (seat, change) = match seat::read(msg) {
            Ok(Some(read)) => read,
            Ok(None) => return Handled::Done,
            Err(why) => return Handled::Refused(why),
        };
        let _guard = self.write_lock.lock().await;
        match seat::count(hub, self.seat_days, &seat, &change).await {
            Ok(Ok(())) => Handled::Done,
            Ok(Err(why)) => Handled::Refused(why),
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }

    async fn handle_projection<T, F>(
        &self,
        msg: &Message,
        read: impl Fn(&Message) -> Result<Option<T>, String>,
        count: impl FnOnce(T) -> F,
    ) -> Handled
    where
        F: Future<Output = Result<Result<(), String>>> + Send,
    {
        let event = match read(msg) {
            Ok(Some(event)) => event,
            Ok(None) => return Handled::Done,
            Err(why) => return Handled::Refused(why),
        };
        let _guard = self.write_lock.lock().await;
        match count(event).await {
            Ok(Ok(())) => Handled::Done,
            Ok(Err(why)) => Handled::Refused(why),
            Err(e) => Handled::Stuck(format!("{e:#}")),
        }
    }

    async fn handle_spent(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        let _guard = self.write_lock.lock().await;
        match spent::publish_if_spent(hub, msg).await {
            Ok(_) => Handled::Done,
            Err(e) => Handled::Stuck(format!("{e:#}")),
        }
    }

    async fn handle_override(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        if msg.env.v != 1 {
            return Handled::Refused(format!("unsupported evt.usage.override v{}", msg.env.v));
        }
        if !schema::accepts("override-record.v1", &msg.body) {
            return Handled::Refused("invalid override-record.v1".into());
        }
        if msg.body["way"] != REWRITE_WAY || msg.body["outcome"] != "done" {
            return Handled::Done;
        }
        let Some(request_id) = msg.body["request"].as_str() else {
            return Handled::Refused("missing override request id".into());
        };
        let (runtime, account) = match parse_override_item(&msg.body["item"]) {
            Ok(pair) => pair,
            Err(e) => return Handled::Refused(e.to_string()),
        };
        let name = usage_doc_name(runtime, &account);
        let _guard = self.write_lock.lock().await;
        match self
            .apply_override_place(hub, &name, &account, request_id, msg.place.seq)
            .await
        {
            Ok(()) => Handled::Done,
            Err(e) => Handled::Stuck(format!("{e:#}")),
        }
    }

    async fn apply_override_place(
        &self,
        hub: &dyn Hub,
        name: &str,
        account: &str,
        request_id: &str,
        evt_place: u64,
    ) -> Result<()> {
        self.settle_pending(hub, Some(name)).await?;
        loop {
            let Some(doc) = hub.doc_get(name).await? else {
                return Ok(());
            };
            let mut record = store::parse_record(name, doc.value)?;
            let forgotten = store::read_forgotten_for(hub, account).await?;
            if store::is_record_forgotten(&record, &forgotten) {
                return Ok(());
            }
            if !advance_override_place(&mut record, request_id, evt_place) {
                return Ok(());
            }
            match hub
                .doc_update(name, serde_json::to_value(&record)?, doc.revision)
                .await
            {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn rewrite(&self, hub: &dyn Hub, req: &Message, ov: &Override) -> Result<WayOutcome> {
        if req.env.v != 1 {
            return Ok(WayOutcome::Refused(format!(
                "unsupported override.usage v{}",
                req.env.v
            )));
        }
        if !schema::accepts("override.usage.v1", &req.body) {
            return Ok(WayOutcome::Refused("invalid override.usage.v1".into()));
        }
        let (runtime, account) = match parse_override_item(&req.body["item"]) {
            Ok(pair) => pair,
            Err(e) => return Ok(WayOutcome::Refused(e.to_string())),
        };
        let buckets: Vec<UsageBucket> =
            match ov.value.as_ref().and_then(|v| v.get("buckets")).cloned() {
                Some(v) => serde_json::from_value(v).context("parsing rewrite buckets")?,
                None => return Ok(WayOutcome::Refused("missing rewrite buckets".into())),
            };
        if buckets.is_empty() {
            return Ok(WayOutcome::Refused("rewrite specifies no buckets".into()));
        }

        let target = usage_doc_name(runtime, &account);
        let journal_key = rewrite_doc_name(&req.env.id);
        let _guard = self.write_lock.lock().await;

        // Finish this request's own journal with hub-error retries before settling others.
        if let Some((jrev, journal)) = read_journal_opt(hub, &journal_key, true).await? {
            return self
                .finish_journal(hub, &journal_key, jrev, journal, true)
                .await;
        }
        self.settle_pending(hub, Some(&target)).await?;

        loop {
            if let Some((jrev, journal)) = read_journal_opt(hub, &journal_key, true).await? {
                return self
                    .finish_journal(hub, &journal_key, jrev, journal, true)
                    .await;
            }

            let Some(doc) = hub.doc_get(&target).await? else {
                let reason = format!("no usage record for {runtime}.{account}: {NO_RECORD}");
                let entry = RewriteJournal::Refused {
                    reason: reason.clone(),
                };
                match hub
                    .doc_create(&journal_key, serde_json::to_value(&entry)?)
                    .await
                {
                    Ok(_) => return Ok(WayOutcome::Refused(reason)),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            };
            let before_val = doc.value.clone();
            let after = store::rewrite_start(hub, &target, &before_val, &buckets)
                .await?
                .and_then(|base| {
                    apply_rewrite(&base, &req.env.id, &buckets).map_err(|e| e.to_string())
                });
            let after_rec = match after {
                Ok(r) => r,
                Err(reason) => {
                    let entry = RewriteJournal::Refused {
                        reason: reason.clone(),
                    };
                    match hub
                        .doc_create(&journal_key, serde_json::to_value(&entry)?)
                        .await
                    {
                        Ok(_) => return Ok(WayOutcome::Refused(reason)),
                        Err(HubError::Conflict { .. }) => continue,
                        Err(err) => return Err(err.into()),
                    }
                }
            };
            let after_val = serde_json::to_value(&after_rec)?;
            let pending = RewriteJournal::Pending {
                target: target.clone(),
                request_id: req.env.id.clone(),
                buckets: buckets.clone(),
                before_rev: doc.revision.0,
                before: before_val,
                after: after_val,
            };
            match hub
                .doc_create(&journal_key, serde_json::to_value(&pending)?)
                .await
            {
                Ok(jrev) => {
                    return self
                        .finish_journal(hub, &journal_key, jrev, pending, true)
                        .await;
                }
                Err(HubError::Conflict { .. }) => continue,
                Err(HubError::Unreachable { .. }) => {
                    // The journal create may have committed before its ack was lost:
                    // retry reading until found (finish it) or known absent (create again).
                    tokio::task::yield_now().await;
                    if let Some((jrev, journal)) = read_journal_opt(hub, &journal_key, true).await?
                    {
                        return self
                            .finish_journal(hub, &journal_key, jrev, journal, true)
                            .await;
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn finish_journal(
        &self,
        hub: &dyn Hub,
        journal_key: &str,
        mut journal_rev: Revision,
        mut journal: RewriteJournal,
        retry_hub: bool,
    ) -> Result<WayOutcome> {
        loop {
            match journal {
                RewriteJournal::Done { changed } => return Ok(WayOutcome::Done(changed)),
                RewriteJournal::Refused { reason } => return Ok(WayOutcome::Refused(reason)),
                RewriteJournal::Pending {
                    target,
                    request_id,
                    buckets,
                    before_rev,
                    before,
                    after,
                } => {
                    let pending_copy = || RewriteJournal::Pending {
                        target: target.clone(),
                        request_id: request_id.clone(),
                        buckets: buckets.clone(),
                        before_rev,
                        before: before.clone(),
                        after: after.clone(),
                    };
                    let doc = match hub.doc_get(&target).await {
                        Ok(Some(doc)) => doc,
                        Ok(None) => {
                            let reason = format!("target {target} disappeared before rewrite");
                            let refused = RewriteJournal::Refused {
                                reason: reason.clone(),
                            };
                            match hub
                                .doc_update(
                                    journal_key,
                                    serde_json::to_value(&refused)?,
                                    journal_rev,
                                )
                                .await
                            {
                                Ok(_) => return Ok(WayOutcome::Refused(reason)),
                                Err(e)
                                    if matches!(e, HubError::Conflict { .. })
                                        || (retry_hub && is_retryable(&e)) =>
                                {
                                    tokio::task::yield_now().await;
                                    (journal_rev, journal) =
                                        read_journal(hub, journal_key, retry_hub).await?;
                                    continue;
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                        Err(e) if retry_hub && is_retryable(&e) => {
                            tokio::task::yield_now().await;
                            (journal_rev, journal) =
                                read_journal(hub, journal_key, retry_hub).await?;
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    };

                    if doc.revision.0 == before_rev {
                        match hub.doc_update(&target, after.clone(), doc.revision).await {
                            Ok(new_rev) => {
                                let changed = Changed {
                                    before: Some(before),
                                    after: Some(after),
                                    revision: Some(new_rev.0),
                                    ..Changed::default()
                                };
                                let done = RewriteJournal::Done {
                                    changed: changed.clone(),
                                };
                                match hub
                                    .doc_update(
                                        journal_key,
                                        serde_json::to_value(&done)?,
                                        journal_rev,
                                    )
                                    .await
                                {
                                    Ok(_) => return Ok(WayOutcome::Done(changed)),
                                    Err(e)
                                        if matches!(e, HubError::Conflict { .. })
                                            || (retry_hub && is_retryable(&e)) =>
                                    {
                                        tokio::task::yield_now().await;
                                        (journal_rev, journal) =
                                            read_journal(hub, journal_key, retry_hub).await?;
                                        continue;
                                    }
                                    Err(e) => return Err(e.into()),
                                }
                            }
                            Err(HubError::Conflict { .. }) => {
                                journal = pending_copy();
                                continue;
                            }
                            Err(e) if retry_hub && is_retryable(&e) => {
                                tokio::task::yield_now().await;
                                (journal_rev, journal) =
                                    read_journal(hub, journal_key, retry_hub).await?;
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }

                    // Target moved since the journal was recorded: either our previous
                    // attempt committed right before a crash/lost ack, or another writer
                    // (e.g. `usage label`) updated it before our write ran.
                    // One that cannot be read holds no rewrite.
                    let already_applied = store::parse_record(&target, doc.value.clone())
                        .ok()
                        .and_then(|current| current.operator)
                        .is_some_and(|op| op.windows.iter().any(|w| w.request == request_id));
                    if already_applied {
                        let changed = Changed {
                            before: Some(before),
                            after: Some(after),
                            revision: Some(doc.revision.0),
                            ..Changed::default()
                        };
                        let done = RewriteJournal::Done {
                            changed: changed.clone(),
                        };
                        match hub
                            .doc_update(journal_key, serde_json::to_value(&done)?, journal_rev)
                            .await
                        {
                            Ok(_) => return Ok(WayOutcome::Done(changed)),
                            Err(e)
                                if matches!(e, HubError::Conflict { .. })
                                    || (retry_hub && is_retryable(&e)) =>
                            {
                                tokio::task::yield_now().await;
                                (journal_rev, journal) =
                                    read_journal(hub, journal_key, retry_hub).await?;
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }

                    // Another writer changed the target before our update ran: recompute
                    // against the current record and update the pending journal entry.
                    let start = match store::rewrite_start(hub, &target, &doc.value, &buckets).await
                    {
                        Ok(start) => start,
                        Err(e)
                            if retry_hub
                                && e.downcast_ref::<HubError>().is_some_and(is_retryable) =>
                        {
                            tokio::task::yield_now().await;
                            (journal_rev, journal) =
                                read_journal(hub, journal_key, retry_hub).await?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    let next = start.and_then(|base| {
                        apply_rewrite(&base, &request_id, &buckets).map_err(|e| e.to_string())
                    });
                    let next_rec = match next {
                        Ok(r) => r,
                        Err(reason) => {
                            let refused = RewriteJournal::Refused {
                                reason: reason.clone(),
                            };
                            match hub
                                .doc_update(
                                    journal_key,
                                    serde_json::to_value(&refused)?,
                                    journal_rev,
                                )
                                .await
                            {
                                Ok(_) => return Ok(WayOutcome::Refused(reason)),
                                Err(e)
                                    if matches!(e, HubError::Conflict { .. })
                                        || (retry_hub && is_retryable(&e)) =>
                                {
                                    tokio::task::yield_now().await;
                                    (journal_rev, journal) =
                                        read_journal(hub, journal_key, retry_hub).await?;
                                    continue;
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                    };
                    let updated_pending = RewriteJournal::Pending {
                        target,
                        request_id,
                        buckets,
                        before_rev: doc.revision.0,
                        before: doc.value,
                        after: serde_json::to_value(&next_rec)?,
                    };
                    match hub
                        .doc_update(
                            journal_key,
                            serde_json::to_value(&updated_pending)?,
                            journal_rev,
                        )
                        .await
                    {
                        Ok(new_jrev) => {
                            journal_rev = new_jrev;
                            journal = updated_pending;
                        }
                        Err(e)
                            if matches!(e, HubError::Conflict { .. })
                                || (retry_hub && is_retryable(&e)) =>
                        {
                            tokio::task::yield_now().await;
                            (journal_rev, journal) =
                                read_journal(hub, journal_key, retry_hub).await?;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
    }
}

fn merge_handled(first: Handled, second: Handled) -> Handled {
    match (first, second) {
        (Handled::Stuck(e), _) | (_, Handled::Stuck(e)) => Handled::Stuck(e),
        (Handled::Refused(why), _) | (_, Handled::Refused(why)) => Handled::Refused(why),
        (Handled::Done, Handled::Done) => Handled::Done,
    }
}

#[async_trait]
impl Unit for UsageService {
    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let hub = ctx.hub.as_ref();
        let count_cost = |change| async move { cost::count(hub, &change).await };
        let count_rollup = |event| async move { rollup::count(hub, &event).await };
        match msg.env.kind.as_str() {
            "evt.bridge.account" => self.handle_account(hub, msg).await,
            "evt.usage.override" => self.handle_override(hub, msg).await,
            task::SEAT => {
                let first = self.handle_task(hub, msg).await;
                if matches!(first, Handled::Stuck(_)) {
                    return first;
                }
                let second = self
                    .handle_projection(msg, rollup::read, count_rollup)
                    .await;
                merge_handled(first, second)
            }
            // A run is of a task or of a control seat, never of both. Each projection validates
            // the message on its own, so a refusal in task or seat (e.g., an out-of-order sum
            // overflow) still lets cost and rollup resolve their own EVT-order state.
            task::RUN => {
                let first = self.handle_task(hub, msg).await;
                if matches!(first, Handled::Stuck(_)) {
                    return first;
                }
                let second = self.handle_seat(hub, msg).await;
                if matches!(second, Handled::Stuck(_)) {
                    return second;
                }
                let third = self.handle_projection(msg, cost::read, count_cost).await;
                if matches!(third, Handled::Stuck(_)) {
                    return third;
                }
                let fourth = self
                    .handle_projection(msg, rollup::read, count_rollup)
                    .await;
                merge_handled(merge_handled(merge_handled(first, second), third), fourth)
            }
            seat::TURN => {
                let first = self.handle_seat(hub, msg).await;
                if matches!(first, Handled::Stuck(_)) {
                    return first;
                }
                if first == Handled::Done {
                    let spent = self.handle_spent(hub, msg).await;
                    if !matches!(spent, Handled::Done) {
                        return spent;
                    }
                }
                let second = self.handle_projection(msg, cost::read, count_cost).await;
                if matches!(second, Handled::Stuck(_)) {
                    return second;
                }
                let third = self
                    .handle_projection(msg, rollup::read, count_rollup)
                    .await;
                merge_handled(merge_handled(first, second), third)
            }
            cost::RECEIPT | cost::ESCAPED | cost::LANDED => {
                let first = self.handle_projection(msg, cost::read, count_cost).await;
                if matches!(first, Handled::Stuck(_)) {
                    return first;
                }
                let second = self
                    .handle_projection(msg, rollup::read, count_rollup)
                    .await;
                merge_handled(first, second)
            }
            cost::PR => self.handle_projection(msg, cost::read, count_cost).await,
            rollup::ISSUE => {
                self.handle_projection(msg, rollup::read, count_rollup)
                    .await
            }
            other => Handled::Refused(format!("{other} is not read by usage")),
        }
    }

    async fn way(&self, ctx: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        if ov.way != REWRITE_WAY {
            return WayOutcome::Refused(format!("{} is not a way of usage", ov.way));
        }
        match self.rewrite(ctx.hub.as_ref(), req, ov).await {
            Ok(outcome) => outcome,
            Err(e) => WayOutcome::Refused(format!(
                "rewrite failed: {e:#}; ask again without --id, as a new request"
            )),
        }
    }
}
