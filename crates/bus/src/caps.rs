//! Subject-scoped access to the capability table (`HGL_CAPS`, hgl-ai#1069): one cell
//! per seat and role, written by the controller or the owner with a compare-and-set,
//! read by every role. A change and its reason are one write: the message that sets
//! or removes a cell carries the decision's stamp and reason as headers, marked until
//! its `decisions.log` line is written. [`Bus::caps_set`] and [`Bus::caps_unset`] hold
//! the whole step — finish any marked message, write with the mark, log, clear — so
//! a later writer (the console's) cannot skip a step. Either may carry the revision its
//! caller read: a command from an older view then changes nothing (hgl-ai#1191).

use async_nats::jetstream::{context::Publish, message::StreamMessage};
use hgl_ai_config::pool_migration::PoolMigration;
use hgl_ai_proto::{
    CAPS_POOL_MIGRATION_KEY, CAPS_PREFIX, Capability, CapsDecision, KV_CAPS, Role, Seat, cap_key,
    cap_key_parts, check_reason, decision_line, reason_decode, reason_encode, utc_now_stamp,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::screen::{ScopedKv, is_put};
use crate::{Bus, BusError, Result, check_value_size, nats};

/// The decision headers a capability message carries.
const DECISION_AT: &str = "Hgl-Caps-Decision-At";
const REASON: &str = "Hgl-Caps-Reason";

/// One live capability cell: the cell and the KV revision that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsEntry {
    pub cell: Capability,
    pub revision: u64,
}

/// The newest message on one capability key: the live cell, if the newest message
/// is a put, the revision of that message (0: no message at all), and the decision
/// it carries — the mark, when its `decisions.log` line is not written yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsMessage {
    pub cell: Option<Capability>,
    pub revision: u64,
    pub decision: Option<CapsDecision>,
}

/// What [`Bus::caps_set`] and [`Bus::caps_unset`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapsWrite {
    /// The change was written at this revision.
    Changed(u64),
    /// The cell already held the wanted state: nothing was written (hgl-ai#1069
    /// guarantee 6), a finished mark apart.
    Unchanged(u64),
    /// The caller's `--if-revision` named another revision than the cell's newest and
    /// the cell did not already hold the wanted state: nothing was written
    /// (hgl-ai#1191).
    Stale { expected: u64, current: u64 },
}

impl Bus {
    async fn caps_kv(&self) -> Result<ScopedKv<'_>> {
        // The probe key is one well-formed capability key (never a bare prefix: its
        // trailing dot makes an invalid subject the hub refuses).
        self.scoped_kv(KV_CAPS, "cap.probe").await
    }

    /// The staged grid and its revision. Live routing only enumerates `cap.*`.
    pub async fn caps_pool_migration(&self) -> Result<Option<(PoolMigration, u64)>> {
        let key = CAPS_POOL_MIGRATION_KEY;
        self.caps_kv()
            .await?
            .get(key)
            .await?
            .filter(is_put)
            .map(|msg| Ok((decode_migration(&msg)?, msg.sequence)))
            .transpose()
    }

    /// Publish both sources in one revision, finishing an interrupted audit on retry.
    /// The expected revision is zero on first publication.
    pub async fn caps_stage_pools(
        &self,
        migration: &PoolMigration,
        reason: &str,
        expected: u64,
    ) -> Result<CapsWrite> {
        let key = CAPS_POOL_MIGRATION_KEY;
        migration.check().map_err(|err| nats(key, err))?;
        let reason = reason.trim();
        check_reason(reason)?;
        let payload = encode(key, migration)?;
        let kv = self.caps_kv().await?;
        let previous = self.finish_pool_migration(&kv).await?;
        let revision = previous.as_ref().map_or(0, |msg| msg.sequence);
        if let Some(msg) = previous.filter(is_put)
            && decode_migration(&msg)? == *migration
        {
            return Ok(CapsWrite::Unchanged(revision));
        }
        if revision != expected {
            return Ok(CapsWrite::Stale {
                expected,
                current: revision,
            });
        }
        let revision = kv
            .update(
                key,
                Publish::build()
                    .payload(payload.into())
                    .header(DECISION_AT, utc_now_stamp())
                    .header(REASON, reason_encode(reason)),
                revision,
            )
            .await?;
        self.finish_pool_migration(&kv).await?;
        Ok(CapsWrite::Changed(revision))
    }

    async fn finish_pool_migration(&self, kv: &ScopedKv<'_>) -> Result<Option<StreamMessage>> {
        let key = CAPS_POOL_MIGRATION_KEY;
        for _ in 0..8 {
            let Some(msg) = kv.get(key).await? else {
                return Ok(None);
            };
            let Some(decision) = read_decision(key, &msg)? else {
                return Ok(Some(msg));
            };
            self.decision_once(&format!(
                "{} capability stage pools (revision {}): {}",
                decision.stamp, msg.sequence, decision.reason
            ))
            .await?;
            match kv
                .update(key, Publish::build().payload(msg.payload), msg.sequence)
                .await
            {
                Ok(_) | Err(BusError::Conflict { .. }) => {}
                Err(err) => return Err(err),
            }
        }
        Err(nats(key, "the marked message kept changing"))
    }

    /// One capability cell, live.
    pub async fn caps_get(&self, key: &str) -> Result<Option<CapsEntry>> {
        let msg = self.caps_last(key).await?;
        Ok(msg.cell.map(|cell| CapsEntry {
            cell,
            revision: msg.revision,
        }))
    }

    /// The newest message on the key — a purge marker included — with its decision,
    /// if it carries one: the compare-and-set revision for [`Bus::caps_update`] and
    /// [`Bus::caps_purge`], which a purged key keeps too (a cell re-set after an
    /// unset replaces the purge marker).
    pub async fn caps_last(&self, key: &str) -> Result<CapsMessage> {
        let Some((seat, role)) = cap_key_parts(key) else {
            return Err(nats(key, "not a capability key"));
        };
        let kv = self.caps_kv().await?;
        match kv.get(key).await? {
            None => Ok(CapsMessage {
                cell: None,
                revision: 0,
                decision: None,
            }),
            Some(m) if !is_put(&m) => Ok(CapsMessage {
                cell: None,
                revision: m.sequence,
                decision: read_decision(key, &m)?,
            }),
            Some(m) => {
                let cell: Capability = decode(key, &m)?;
                cell.check()?;
                if cell.seat != seat || cell.role != role {
                    return Err(nats(key, "cell differs from its key"));
                }
                Ok(CapsMessage {
                    cell: Some(cell),
                    revision: m.sequence,
                    decision: read_decision(key, &m)?,
                })
            }
        }
    }

    /// Every live capability cell, in key order.
    pub async fn caps_list(&self) -> Result<Vec<CapsEntry>> {
        let kv = self.caps_kv().await?;
        let mut out = Vec::new();
        for rest in kv.keys(CAPS_PREFIX).await? {
            let key = format!("{CAPS_PREFIX}{rest}");
            if let Some(entry) = self.caps_get(&key).await? {
                out.push(entry);
            }
        }
        out.sort_by_key(|e| cap_key(&e.cell.seat, e.cell.role));
        Ok(out)
    }

    /// Write one revision of a cell: create when `revision` is 0, else the
    /// compare-and-set replace. One writer wins; the loser sees the conflict
    /// (PC-11). A decision marks the message until its line is logged. Returns the
    /// new revision. Crate-private: library callers go through [`Bus::caps_set`]
    /// and [`Bus::caps_unset`], which hold the whole step — a raw write could
    /// replace a marked message and lose its decision.
    pub(crate) async fn caps_update(
        &self,
        cell: &Capability,
        revision: u64,
        decision: Option<&CapsDecision>,
    ) -> Result<u64> {
        cell.check()?;
        if let Some(d) = decision {
            d.check()?;
        }
        let key = cap_key(&cell.seat, cell.role);
        let payload = encode(&key, cell)?;
        let kv = self.caps_kv().await?;
        let mut publish = Publish::build().payload(payload.into());
        if let Some(d) = decision {
            publish = publish
                .header(DECISION_AT, d.stamp.as_str())
                .header(REASON, reason_encode(&d.reason));
        }
        kv.update(&key, publish, revision).await
    }

    /// Delete a cell and its history, compare-and-set on `revision`: another
    /// writer's change makes this fail with [`BusError::Conflict`]. A decision
    /// marks the delete marker until its line is logged. Returns the revision of
    /// the delete. Crate-private, as [`Bus::caps_update`].
    pub(crate) async fn caps_purge(
        &self,
        key: &str,
        revision: u64,
        decision: Option<&CapsDecision>,
    ) -> Result<u64> {
        if cap_key_parts(key).is_none() {
            return Err(nats(key, "not a capability key"));
        }
        if let Some(d) = decision {
            d.check()?;
        }
        let stamp = decision.map(|d| d.stamp.as_str()).unwrap_or("");
        let reason = decision
            .map(|d| reason_encode(&d.reason))
            .unwrap_or_default();
        let mut extra = Vec::new();
        if decision.is_some() {
            extra.push((DECISION_AT, stamp));
            extra.push((REASON, reason.as_str()));
        }
        self.caps_kv().await?.purge_at(key, revision, &extra).await
    }

    /// Log the line of a marked message on this cell and clear its mark, whoever
    /// made it (hgl-ai#1069 guarantee 5). Returns the unmarked message the loop
    /// actually observed: the snapshot [`Bus::caps_set`] and [`Bus::caps_unset`]
    /// compare and compare-and-set on, so a message another writer marks after
    /// this observation conflicts instead of being replaced.
    pub async fn caps_finish_marks(&self, key: &str) -> Result<CapsMessage> {
        if cap_key_parts(key).is_none() {
            return Err(nats(key, "not a capability key"));
        }
        for _ in 0..8 {
            let msg = self.caps_last(key).await?;
            let Some(decision) = msg.decision else {
                return Ok(msg);
            };
            let (seat, role) = cap_key_parts(key).expect("checked above");
            let line = decision_line(
                if msg.cell.is_some() { "set" } else { "unset" },
                &seat,
                role,
                msg.revision,
                &decision,
            );
            self.decision_once(&line).await?;
            // Clear the mark: rewrite the cell or the delete marker without the
            // decision. Another writer's rewrite is a win too.
            match &msg.cell {
                Some(cell) => match self.caps_update(cell, msg.revision, None).await {
                    Ok(_) | Err(BusError::Conflict { .. }) => {}
                    Err(e) => return Err(e),
                },
                None => match self.caps_purge(key, msg.revision, None).await {
                    Ok(_) | Err(BusError::Conflict { .. }) => {}
                    Err(e) => return Err(e),
                },
            }
        }
        Err(nats(key, "the marked message kept changing"))
    }

    /// One `set`: finish any marked message on the cell, then write the cell with
    /// its own mark, log the line and clear the mark. A cell that already holds the
    /// wanted value is not written (guarantee 6). With `if_revision`, a cell whose
    /// newest revision differs is not written either: the outcome is
    /// [`CapsWrite::Unchanged`] when it holds the wanted value (a retry of a command
    /// that succeeded) and [`CapsWrite::Stale`] naming both revisions otherwise
    /// (hgl-ai#1191). The compare-and-set runs on the snapshot
    /// [`Bus::caps_finish_marks`] observed, so a message another writer marks
    /// meanwhile conflicts instead of being replaced. Returns the outcome.
    pub async fn caps_set(
        &self,
        cell: &Capability,
        reason: &str,
        if_revision: Option<u64>,
    ) -> Result<CapsWrite> {
        cell.check()?;
        let reason = reason.trim();
        check_reason(reason)?;
        let key = cap_key(&cell.seat, cell.role);
        let msg = self.caps_finish_marks(&key).await?;
        if msg.cell.as_ref() == Some(cell) {
            return Ok(CapsWrite::Unchanged(msg.revision));
        }
        if let Some(expected) = if_revision
            && msg.revision != expected
        {
            return Ok(CapsWrite::Stale {
                expected,
                current: msg.revision,
            });
        }
        let decision = CapsDecision {
            stamp: utc_now_stamp(),
            reason: reason.to_string(),
        };
        let revision = self
            .caps_update(cell, msg.revision, Some(&decision))
            .await?;
        self.caps_finish_marks(&key).await?;
        Ok(CapsWrite::Changed(revision))
    }

    /// One `unset`: finish any marked message on the cell, then delete the cell
    /// with its own mark, log the line and clear the mark. A cell that is already
    /// gone is not written (guarantee 6). With `if_revision`, a cell whose newest
    /// revision differs is not written either: the outcome is
    /// [`CapsWrite::Unchanged`] when it is already gone (a retry of a command that
    /// succeeded) and [`CapsWrite::Stale`] naming both revisions otherwise
    /// (hgl-ai#1191). The compare-and-set runs on the snapshot
    /// [`Bus::caps_finish_marks`] observed. Returns the outcome.
    pub async fn caps_unset(
        &self,
        seat: &Seat,
        role: Role,
        reason: &str,
        if_revision: Option<u64>,
    ) -> Result<CapsWrite> {
        let reason = reason.trim();
        check_reason(reason)?;
        let key = cap_key(seat, role);
        let msg = self.caps_finish_marks(&key).await?;
        if msg.cell.is_none() {
            return Ok(CapsWrite::Unchanged(msg.revision));
        }
        if let Some(expected) = if_revision
            && msg.revision != expected
        {
            return Ok(CapsWrite::Stale {
                expected,
                current: msg.revision,
            });
        }
        let decision = CapsDecision {
            stamp: utc_now_stamp(),
            reason: reason.to_string(),
        };
        let revision = self.caps_purge(&key, msg.revision, Some(&decision)).await?;
        self.caps_finish_marks(&key).await?;
        Ok(CapsWrite::Changed(revision))
    }

    /// The raw cell write, for a test fixture of an interrupted decision (a stop
    /// after the write and before the log append, hgl-ai#1069). Library callers
    /// use [`Bus::caps_set`], which holds the whole step.
    #[cfg(feature = "integration-tests")]
    pub async fn caps_update_fixture(
        &self,
        cell: &Capability,
        revision: u64,
        decision: Option<&CapsDecision>,
    ) -> Result<u64> {
        self.caps_update(cell, revision, decision).await
    }

    /// The raw delete write, for the same test fixture.
    #[cfg(feature = "integration-tests")]
    pub async fn caps_purge_fixture(
        &self,
        key: &str,
        revision: u64,
        decision: Option<&CapsDecision>,
    ) -> Result<u64> {
        self.caps_purge(key, revision, decision).await
    }
}

/// The decision headers of one message, if any: both or neither.
fn read_decision(key: &str, m: &StreamMessage) -> Result<Option<CapsDecision>> {
    let at = m.headers.get(DECISION_AT);
    let reason = m.headers.get(REASON);
    match (at, reason) {
        (None, None) => Ok(None),
        (Some(at), Some(reason)) => {
            let at = at.as_str().to_string();
            let reason = reason.as_str();
            let reason = reason_decode(reason).map_err(|e| nats(key, e))?;
            let decision = CapsDecision { stamp: at, reason };
            decision.check().map_err(|e| nats(key, e))?;
            Ok(Some(decision))
        }
        _ => Err(nats(key, "the message carries only half a decision")),
    }
}

fn encode(key: &str, value: &impl Serialize) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(value).map_err(|e| nats(key, e))?;
    check_value_size(key, payload.len())?;
    Ok(payload)
}

fn decode<T: DeserializeOwned>(key: &str, m: &StreamMessage) -> Result<T> {
    serde_json::from_slice(&m.payload).map_err(|e| nats(key, e))
}

fn decode_migration(msg: &StreamMessage) -> Result<PoolMigration> {
    let key = CAPS_POOL_MIGRATION_KEY;
    let migration: PoolMigration = decode(key, msg)?;
    migration.check().map_err(|err| nats(key, err))?;
    Ok(migration)
}
