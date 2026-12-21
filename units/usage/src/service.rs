//! The `usage` hub service: consumes `evt.bridge.account.v1` and its own
//! `evt.usage.override`, serves `req.usage.override` (`rewrite`), and keeps
//! `doc.usage.account.<runtime>.<account>`.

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

use crate::fold::{
    AccountReading, FoldOutcome, advance_override_place, apply_rewrite, fold_reading,
    parse_override_item,
};
use crate::record::{UsageBucket, UsageRecord, rewrite_doc_name, usage_doc_name};
use crate::schema;
use crate::store;

const REWRITE_WAY: &str = "rewrite";

/// Idempotency and crash-recovery journal for a `rewrite` override (`doc.usage.rewrite.<id>`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum RewriteJournal {
    Pending {
        target: String,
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

/// Single-writer usage service over `hgl_ai_kit::Hub`.
#[derive(Default)]
pub struct UsageService {
    write_lock: Mutex<()>,
}

/// Start the `usage` service on `hub`.
pub async fn start(hub: Arc<dyn Hub>) -> hub::Result<Running> {
    Service::new("usage", env!("CARGO_PKG_VERSION"), hub)
        .consume(&["evt.bridge.account", "evt.usage.override"])
        .ways(&[REWRITE_WAY])
        .start(UsageService::default())
        .await
}

impl UsageService {
    async fn handle_account(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        if msg.env.v != 1 {
            return Handled::Refused(format!("unsupported evt.bridge.account v{}", msg.env.v));
        }
        if !schema::accepts("evt.bridge.account.v1", &msg.body) {
            return Handled::Refused("invalid evt.bridge.account.v1".into());
        }
        if msg.body["signed_in"] == false {
            return Handled::Done;
        }
        let reading: AccountReading = match serde_json::from_value(msg.body.clone()) {
            Ok(r) => r,
            Err(e) => return Handled::Refused(format!("invalid evt.bridge.account.v1: {e}")),
        };
        let _guard = self.write_lock.lock().await;
        match self.apply_reading(hub, &reading, msg.place.seq).await {
            Ok(()) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }

    async fn apply_reading(
        &self,
        hub: &dyn Hub,
        reading: &AccountReading,
        place: u64,
    ) -> Result<()> {
        let name = usage_doc_name(reading.runtime, &reading.account);
        let (outcome, written_record) = loop {
            let current = store::load_record(hub, &name).await?;
            let prev = current.as_ref().map(|(r, _)| r);
            let label = store::read_label(hub, &reading.account).await?;
            let folded = fold_reading(prev, reading, place, label)?;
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
                other => break (other, prev.cloned()),
            }
        };
        if matches!(outcome, FoldOutcome::Redelivered)
            && let Some(rec) = written_record.as_ref()
        {
            store::supersede(hub, rec).await?;
        }
        Ok(())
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
        match store::update_cas(hub, &name, |doc| {
            let Some(doc) = doc else {
                return Ok(None);
            };
            let mut record: UsageRecord = serde_json::from_value(doc.value.clone())
                .with_context(|| format!("reading {name}"))?;
            if advance_override_place(&mut record, request_id, msg.place.seq) {
                Ok(Some(serde_json::to_value(&record)?))
            } else {
                Ok(None)
            }
        })
        .await
        {
            Ok(_) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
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

        loop {
            if let Some(jdoc) = hub.doc_get(&journal_key).await? {
                let journal: RewriteJournal = serde_json::from_value(jdoc.value)
                    .with_context(|| format!("reading {journal_key}"))?;
                return self
                    .finish_journal(
                        hub,
                        &req.env.id,
                        &journal_key,
                        jdoc.revision,
                        journal,
                        &buckets,
                    )
                    .await;
            }

            let Some(doc) = hub.doc_get(&target).await? else {
                let reason = format!("no usage record for {runtime}.{account}");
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
            let before_rec: UsageRecord = serde_json::from_value(before_val.clone())
                .with_context(|| format!("reading {target}"))?;
            let after_rec = match apply_rewrite(&before_rec, &req.env.id, &buckets) {
                Ok(r) => r,
                Err(e) => {
                    let reason = e.to_string();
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
                        .finish_journal(hub, &req.env.id, &journal_key, jrev, pending, &buckets)
                        .await;
                }
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn finish_journal(
        &self,
        hub: &dyn Hub,
        request_id: &str,
        journal_key: &str,
        mut journal_rev: Revision,
        mut journal: RewriteJournal,
        buckets: &[UsageBucket],
    ) -> Result<WayOutcome> {
        loop {
            match journal {
                RewriteJournal::Done { changed } => return Ok(WayOutcome::Done(changed)),
                RewriteJournal::Refused { reason } => return Ok(WayOutcome::Refused(reason)),
                RewriteJournal::Pending {
                    target,
                    before_rev,
                    before,
                    after,
                } => {
                    let Some(doc) = hub.doc_get(&target).await? else {
                        let reason = format!("target {target} disappeared before rewrite");
                        let refused = RewriteJournal::Refused {
                            reason: reason.clone(),
                        };
                        match hub
                            .doc_update(journal_key, serde_json::to_value(&refused)?, journal_rev)
                            .await
                        {
                            Ok(_) => return Ok(WayOutcome::Refused(reason)),
                            Err(HubError::Conflict { .. }) => {
                                let fresh =
                                    hub.doc_get(journal_key).await?.context("journal gone")?;
                                journal_rev = fresh.revision;
                                journal = serde_json::from_value(fresh.value)?;
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        }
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
                                    Err(HubError::Conflict { .. }) => {
                                        let fresh = hub
                                            .doc_get(journal_key)
                                            .await?
                                            .context("journal gone")?;
                                        journal_rev = fresh.revision;
                                        journal = serde_json::from_value(fresh.value)?;
                                        continue;
                                    }
                                    Err(e) => return Err(e.into()),
                                }
                            }
                            Err(HubError::Conflict { .. }) => {
                                journal = RewriteJournal::Pending {
                                    target,
                                    before_rev,
                                    before,
                                    after,
                                };
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }

                    // Target moved since the journal was recorded: either our previous
                    // attempt committed right before a crash, or another writer raced us.
                    let current_rec: UsageRecord = serde_json::from_value(doc.value.clone())
                        .with_context(|| format!("reading {target}"))?;
                    let already_applied = current_rec
                        .operator
                        .as_ref()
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
                            Err(HubError::Conflict { .. }) => {
                                let fresh =
                                    hub.doc_get(journal_key).await?.context("journal gone")?;
                                journal_rev = fresh.revision;
                                journal = serde_json::from_value(fresh.value)?;
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }

                    // Another writer changed the target before our update ran: recompute
                    // against the current record and update the pending journal entry.
                    let next_rec = match apply_rewrite(&current_rec, request_id, buckets) {
                        Ok(r) => r,
                        Err(e) => {
                            let reason = e.to_string();
                            let refused = RewriteJournal::Refused {
                                reason: reason.clone(),
                            };
                            let _ = hub
                                .doc_update(
                                    journal_key,
                                    serde_json::to_value(&refused)?,
                                    journal_rev,
                                )
                                .await;
                            return Ok(WayOutcome::Refused(reason));
                        }
                    };
                    let updated_pending = RewriteJournal::Pending {
                        target,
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
                        Err(HubError::Conflict { .. }) => {
                            let fresh = hub.doc_get(journal_key).await?.context("journal gone")?;
                            journal_rev = fresh.revision;
                            journal = serde_json::from_value(fresh.value)?;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Unit for UsageService {
    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        match msg.env.kind.as_str() {
            "evt.bridge.account" => self.handle_account(ctx.hub.as_ref(), msg).await,
            "evt.usage.override" => self.handle_override(ctx.hub.as_ref(), msg).await,
            other => Handled::Refused(format!("{other} is not read by usage")),
        }
    }

    async fn way(&self, ctx: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        if ov.way != REWRITE_WAY {
            return WayOutcome::Refused(format!("{} is not a way of usage", ov.way));
        }
        match self.rewrite(ctx.hub.as_ref(), req, ov).await {
            Ok(outcome) => outcome,
            Err(e) => WayOutcome::Refused(format!("rewrite failed: {e}")),
        }
    }
}
