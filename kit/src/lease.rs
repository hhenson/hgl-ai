//! One lease and one fence per document. Adapted from v2's `crates/bus/src/leases.rs`
//! and `fence.rs` at 96f595fd. The document revision plays both the lease revision
//! and the last sequence under the landing filter. Taking the lease therefore fences
//! even a previous holder's write already on its way to the store.

use std::sync::Arc;

use chrono::Duration;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Doc, Hub, HubError, Revision, Time};

pub(crate) mod suite;

const FIELD: &str = "_lease";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockRecord {
    pub holder: String,
    pub acquired_at: Time,
    /// Random per acquisition, even for the same holder in the same second.
    pub token: String,
    /// The first instant at which the lease is no longer held.
    pub until: Time,
}

#[derive(Debug, thiserror::Error)]
pub enum LeaseError {
    #[error("{name} is held by {holder} since {since}")]
    Held {
        name: String,
        holder: String,
        since: Time,
    },
    #[error("lost lease {name}")]
    LeaseLost { name: String },
    #[error(transparent)]
    Hub(#[from] HubError),
}

type Result<T> = std::result::Result<T, LeaseError>;

fn invalid(name: &str) -> HubError {
    HubError::Invalid(format!("invalid lease document {name}"))
}

fn split(mut doc: Doc) -> Result<(Value, Option<LockRecord>)> {
    let record = doc
        .value
        .as_object_mut()
        .ok_or_else(|| invalid(&doc.name))?
        .remove(FIELD)
        .map(serde_json::from_value::<LockRecord>)
        .transpose()
        .map_err(|_| invalid(&doc.name))?;
    Ok((doc.value, record))
}

fn encode(name: &str, mut value: Value, record: &LockRecord) -> Result<Value> {
    let fields = value.as_object_mut().ok_or_else(|| invalid(name))?;
    if fields.insert(FIELD.into(), json!(record)).is_some() {
        return Err(invalid(name).into());
    }
    Ok(value)
}

fn deadline(now: Time, ttl: Duration) -> Result<Time> {
    now.checked_add_signed(ttl)
        .filter(|t| *t > now)
        .ok_or_else(|| HubError::Invalid("invalid lease duration".into()).into())
}

/// Who holds the lease now. An expired record can stay alongside the protected data.
pub async fn lock_get(hub: &dyn Hub, name: &str) -> Result<Option<LockRecord>> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(None);
    };
    Ok(split(doc)?.1.filter(|r| r.until > hub.clock().now()))
}

/// Acquire a document by create-if-absent or replace its free or expired lease at
/// the revision read. Existing fields survive. The first acquisition starts with
/// an empty object. Seed it with [Hub::doc_create] first if required by its contract.
pub async fn lock_acquire(
    hub: Arc<dyn Hub>,
    name: &str,
    holder: &str,
    ttl: Duration,
) -> Result<Lease> {
    acquire(hub, name, holder, ttl, None).await
}

/// Take over from a holder known dead. Bind that decision to the observed record,
/// so even a restart under the same name wins the race.
pub async fn lock_take_over(
    hub: Arc<dyn Hub>,
    name: &str,
    holder: &str,
    ttl: Duration,
    stale: &LockRecord,
) -> Result<Lease> {
    acquire(hub, name, holder, ttl, Some(stale)).await
}

async fn acquire(
    hub: Arc<dyn Hub>,
    name: &str,
    holder: &str,
    ttl: Duration,
    stale: Option<&LockRecord>,
) -> Result<Lease> {
    let doc = hub.doc_get(name).await?;
    let now = hub.clock().now();
    let held = |r: LockRecord| LeaseError::Held {
        name: name.into(),
        holder: r.holder,
        since: r.acquired_at,
    };
    let (value, expected) = if let Some(doc) = doc {
        let revision = doc.revision;
        let (value, previous) = split(doc)?;
        if let Some(r) = previous
            && r.until > now
            && Some(&r) != stale
        {
            return Err(held(r));
        }
        (value, Some(revision))
    } else {
        (json!({}), None)
    };
    let record = LockRecord {
        holder: holder.into(),
        acquired_at: now,
        token: uuid::Uuid::new_v4().simple().to_string(),
        until: deadline(now, ttl)?,
    };
    let body = encode(name, value.clone(), &record)?;
    let written = match expected {
        None => hub.doc_create(name, body).await,
        Some(r) => hub.doc_update(name, body, r).await,
    };
    let generation = match written {
        Ok(r) => r,
        Err(e @ HubError::Conflict { .. }) => {
            return Err(match lock_get(hub.as_ref(), name).await? {
                Some(r) => held(r),
                None => e.into(),
            });
        }
        Err(e) => return Err(e.into()),
    };
    let lease = Lease {
        hub,
        name: name.into(),
        record,
        ttl,
        generation,
        revision: generation,
        value,
        refreshing: None,
    };
    lease.check_time()?;
    Ok(lease)
}

/// A single writer. Keep the revision with any state read for a later write.
pub struct Lease {
    hub: Arc<dyn Hub>,
    name: String,
    record: LockRecord,
    ttl: Duration,
    generation: Revision,
    revision: Revision,
    value: Value,
    /// Deadline of a refresh whose answer might have been lost.
    refreshing: Option<Time>,
}

enum Change<'a> {
    Refresh(&'a LockRecord),
    Write(&'a Value),
    Release,
}

impl Lease {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn record(&self) -> &LockRecord {
        &self.record
    }
    /// The revision that created this lease, stable across refreshes and writes.
    pub fn generation(&self) -> Revision {
        self.generation
    }
    /// The last confirmed fence token.
    pub fn revision(&self) -> Revision {
        self.revision
    }
    /// The protected fields at [Self::revision], without the reserved `_lease` field.
    pub fn value(&self) -> &Value {
        &self.value
    }

    fn lost(&self) -> LeaseError {
        LeaseError::LeaseLost {
            name: self.name.clone(),
        }
    }

    fn check_time(&self) -> Result<()> {
        if self.hub.clock().now() >= self.record.until {
            return Err(self.lost());
        }
        Ok(())
    }

    // Check the token too, even at an equal revision (a recreated bucket).
    // Only adopt a pending refresh with the same token and unchanged data.
    async fn confirm(&mut self) -> Result<()> {
        let doc = self
            .hub
            .doc_get(&self.name)
            .await?
            .ok_or_else(|| self.lost())?;
        let revision = doc.revision;
        let (value, record) = split(doc)?;
        let mut expected = self.record.clone();
        let later = revision > self.revision;
        if later {
            expected.until = self.refreshing.ok_or_else(|| self.lost())?;
        } else if revision != self.revision {
            return Err(self.lost());
        }
        if record.as_ref() != Some(&expected) || value != self.value {
            return Err(self.lost());
        }
        self.record = expected;
        self.revision = revision;
        if later {
            self.refreshing = None;
        }
        self.check_time()
    }

    async fn replace(&self, body: Value) -> Result<Revision> {
        match self.hub.doc_update(&self.name, body, self.revision).await {
            Ok(r) => Ok(r),
            Err(HubError::Conflict { .. }) => Err(self.lost()),
            Err(e) => Err(e.into()),
        }
    }

    /// Extend by the original duration from now. Call well before expiry.
    pub async fn refresh(&mut self) -> Result<()> {
        let (revision, record) = self.write_refresh().await?;
        self.revision = revision;
        self.record = record;
        self.refreshing = None;
        self.check_time()
    }

    async fn write_refresh(&mut self) -> Result<(Revision, LockRecord)> {
        self.confirm().await?;
        let until = deadline(self.hub.clock().now(), self.ttl)?;
        let record = LockRecord {
            until,
            ..self.record.clone()
        };
        Ok((self.update(Change::Refresh(&record)).await?, record))
    }

    // A cancelled refresh can also commit *between* confirm and the CAS.
    // Retry only a definite conflict, once, rebuilding the body with the
    // adopted deadline. A data write keeps the pending refresh until success.
    async fn update(&mut self, change: Change<'_>) -> Result<Revision> {
        let body = |lease: &mut Self| match change {
            Change::Refresh(record) => {
                lease.refreshing = Some(record.until);
                encode(&lease.name, lease.value.clone(), record)
            }
            Change::Write(value) => encode(&lease.name, value.clone(), &lease.record),
            Change::Release => Ok(lease.value.clone()),
        };
        let pending = self.refreshing;
        let first = body(self)?;
        let written = self.replace(first).await;
        if pending.is_none() || !matches!(written, Err(LeaseError::LeaseLost { .. })) {
            return written;
        }
        self.refreshing = pending;
        let before = self.revision;
        self.confirm().await?;
        if self.revision == before {
            return Err(self.lost());
        }
        let retry = body(self)?;
        self.replace(retry).await
    }

    /// Clear only our lease, retaining the protected fields. False means this
    /// handle could not clear it. After an unanswered data write our record may
    /// still be live at a later revision. Save [Self::record] before releasing
    /// if you may need to recover with [lock_take_over].
    pub async fn release(mut self) -> Result<bool> {
        let result = async {
            self.confirm().await?;
            self.update(Change::Release).await
        }
        .await;
        match result {
            Ok(_) => Ok(true),
            Err(LeaseError::LeaseLost { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Replace the fields read at `token`, returning the next token. Only our own
/// pending refresh with unchanged fields may advance that revision first.
/// Omit a field to remove it. Writes do not renew the lease.
///
/// After an unanswered data write, stop using this handle. Check [Hub::doc_get]
/// and use [lock_take_over] only for your own abandoned acquisition. Check the
/// new lease's [Lease::value] for the operation before deciding whether to retry.
pub async fn fenced_write(lease: &mut Lease, token: Revision, value: Value) -> Result<Revision> {
    if token != lease.revision {
        return Err(HubError::Conflict {
            key: lease.name.clone(),
            expected: token.0,
        }
        .into());
    }
    lease.confirm().await?;
    lease.revision = lease.update(Change::Write(&value)).await?;
    lease.refreshing = None;
    lease.value = value;
    Ok(lease.revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::memory::MemoryHub;

    const NAME: &str = "doc.docs.queue";
    const TTL: Duration = Duration::seconds(10);

    #[tokio::test]
    async fn write_paused_at_the_store_loses_to_takeover() {
        let (memory, clock) = MemoryHub::scripted();
        let a = Arc::new(memory.connect("docs"));
        let b = Arc::new(memory.connect("docs"));
        let mut old = lock_acquire(a, NAME, "old", TTL).await.unwrap();
        // Even with a pending refresh, a successor's revision cannot be adopted.
        cancel_before_commit(&memory, &mut old).await;
        let token = old.revision();
        let gate = memory.gate(&format!("put:{NAME}"));
        let (result, next) = tokio::join!(
            fenced_write(&mut old, token, json!({"state":"old"})),
            async {
                gate.reached().await;
                clock.advance(TTL);
                let mut next = lock_acquire(b.clone(), NAME, "new", TTL).await.unwrap();
                let token = next.revision();
                fenced_write(&mut next, token, json!({"state":"new"}))
                    .await
                    .unwrap();
                gate.open();
                next
            }
        );
        assert!(matches!(result, Err(LeaseError::LeaseLost { .. })));
        let doc = b.doc_get(NAME).await.unwrap().unwrap();
        assert_eq!(doc.revision, next.revision());
        assert_eq!(doc.value["state"], "new");
    }

    #[tokio::test]
    async fn cancellation_recovers_only_a_refresh() {
        let (memory, clock) = MemoryHub::scripted();
        let hub = Arc::new(memory.connect("docs"));
        let mut lease = lock_acquire(hub.clone(), NAME, "writer", TTL)
            .await
            .unwrap();
        clock.advance(TTL / 2);
        let gate = memory.gate(&format!("wrote:{NAME}"));
        tokio::select! {
            r = lease.refresh() => panic!("early refresh reply: {r:?}"),
            () = gate.reached() => {}
        }
        let committed = hub.doc_get(NAME).await.unwrap().unwrap().revision;
        assert!(committed > lease.revision());
        lease.refresh().await.unwrap();
        assert!(lease.revision() > committed);

        let token = lease.revision();
        let gate = memory.gate(&format!("wrote:{NAME}"));
        tokio::select! {
            r = fenced_write(&mut lease, token, json!({"count":1})) => panic!("early write reply: {r:?}"),
            () = gate.reached() => {}
        }
        assert!(matches!(
            lease.refresh().await,
            Err(LeaseError::LeaseLost { .. })
        ));
        let saved = lease.record().clone();
        assert!(!lease.release().await.unwrap());
        assert_eq!(hub.doc_get(NAME).await.unwrap().unwrap().value["count"], 1);
        assert_eq!(
            lock_get(hub.as_ref(), NAME).await.unwrap().as_ref(),
            Some(&saved)
        );
        let recovered = lock_take_over(hub, NAME, "writer", TTL, &saved)
            .await
            .unwrap();
        assert_ne!(recovered.record().token, saved.token);
        assert_eq!(recovered.value()["count"], 1);
        assert!(recovered.release().await.unwrap());
    }

    async fn cancel_before_commit(memory: &MemoryHub, lease: &mut Lease) -> LockRecord {
        let gate = memory.gate(&format!("put:{NAME}"));
        tokio::select! {
            r = lease.refresh() => panic!("early refresh reply: {r:?}"),
            () = gate.reached() => {}
        }
        let mut delayed = lease.record().clone();
        delayed.until = lease.refreshing.unwrap();
        delayed
    }

    #[tokio::test]
    async fn delayed_refresh_commits_during_fenced_write() {
        let (memory, clock) = MemoryHub::scripted();
        let hub = Arc::new(memory.connect("docs"));
        let mut lease = lock_acquire(hub.clone(), NAME, "writer", TTL)
            .await
            .unwrap();
        clock.advance(TTL / 2);
        let delayed = cancel_before_commit(&memory, &mut lease).await;
        let body = encode(NAME, lease.value().clone(), &delayed).unwrap();
        let token = lease.revision();
        let gate = memory.gate(&format!("put:{NAME}"));
        let (written, refreshed) =
            tokio::join!(fenced_write(&mut lease, token, json!({"count":1})), async {
                gate.reached().await;
                let revision = hub.doc_update(NAME, body, token).await.unwrap();
                gate.open();
                revision
            });
        assert!(written.unwrap() > refreshed);
        assert_eq!(lease.record(), &delayed);
        let doc = hub.doc_get(NAME).await.unwrap().unwrap();
        assert_eq!(doc.revision, lease.revision());
        assert_eq!(split(doc).unwrap(), (json!({"count":1}), Some(delayed)));
        lease.refresh().await.unwrap();
        assert!(lease.release().await.unwrap());
        let next = lock_acquire(hub, NAME, "next", TTL).await.unwrap();
        assert_eq!(next.value()["count"], 1);
    }

    #[tokio::test]
    async fn pending_refresh_cannot_cover_a_change_to_the_data() {
        let (memory, clock) = MemoryHub::scripted();
        let hub = Arc::new(memory.connect("docs"));
        let mut lease = lock_acquire(hub.clone(), NAME, "writer", TTL)
            .await
            .unwrap();
        clock.advance(TTL / 2);
        let delayed = cancel_before_commit(&memory, &mut lease).await;
        let token = lease.revision();
        let body = encode(NAME, json!({"count":1}), &delayed).unwrap();
        let changed = hub.doc_update(NAME, body, token).await.unwrap();
        assert!(matches!(
            fenced_write(&mut lease, token, json!({"count":2})).await,
            Err(LeaseError::LeaseLost { .. })
        ));
        assert!(!lease.release().await.unwrap());
        assert_eq!(hub.doc_get(NAME).await.unwrap().unwrap().revision, changed);
    }

    #[tokio::test]
    async fn delayed_refresh_commits_during_release() {
        let (memory, clock) = MemoryHub::scripted();
        let hub = Arc::new(memory.connect("docs"));
        let mut lease = lock_acquire(hub.clone(), NAME, "writer", TTL)
            .await
            .unwrap();
        clock.advance(TTL / 2);
        let delayed = cancel_before_commit(&memory, &mut lease).await;
        // Submit the cancelled call's update after release has read its revision.
        let body = encode(NAME, lease.value().clone(), &delayed).unwrap();
        let revision = lease.revision();
        let gate = memory.gate(&format!("put:{NAME}"));
        let (released, ()) = tokio::join!(lease.release(), async {
            gate.reached().await;
            hub.doc_update(NAME, body, revision).await.unwrap();
            gate.open();
        });
        assert!(released.unwrap());
        assert_eq!(lock_get(hub.as_ref(), NAME).await.unwrap(), None);
    }

    #[tokio::test]
    async fn bad_input_and_hub_failure_never_replace_the_lease() {
        let (memory, _) = MemoryHub::scripted();
        let hub = Arc::new(memory.connect("docs"));
        assert!(
            lock_acquire(hub.clone(), NAME, "writer", Duration::zero())
                .await
                .is_err()
        );
        assert!(hub.doc_get(NAME).await.unwrap().is_none());
        let mut lease = lock_acquire(hub.clone(), NAME, "writer", TTL)
            .await
            .unwrap();
        let token = lease.revision();
        for invalid in [json!(null), json!({"_lease":null})] {
            assert!(matches!(
                fenced_write(&mut lease, token, invalid).await,
                Err(LeaseError::Hub(HubError::Invalid(_)))
            ));
        }
        memory.cut(NAME, 0);
        assert!(matches!(
            fenced_write(&mut lease, token, json!({})).await,
            Err(LeaseError::Hub(HubError::Unreachable { .. }))
        ));
        assert_eq!(hub.doc_get(NAME).await.unwrap().unwrap().revision, token);
        hub.doc_update(NAME, json!({"_lease":null}), token)
            .await
            .unwrap();
        assert!(matches!(
            lock_acquire(hub, NAME, "other", TTL).await,
            Err(LeaseError::Hub(HubError::Invalid(_)))
        ));
    }
}
