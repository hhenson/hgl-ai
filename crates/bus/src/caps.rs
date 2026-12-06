//! Subject-scoped access to the capability table (`HGL_CAPS`, hgl-ai#1069): one cell
//! per seat and role, written by the controller or the owner with a compare-and-set,
//! read by every role. A cell's KV revision is the table's revision of that row; each
//! change is recorded in `decisions.log` with its reason by the caller.

use async_nats::jetstream::{context::Publish, message::StreamMessage};
use hgl_ai_proto::{
    CAPS_PREFIX, Capability, KV_CAPS, Role, Seat, cap_key, cap_key_parts, pending_cell_prefix,
    pending_key_parts,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::screen::{ScopedKv, is_put};
use crate::{Bus, BusError, Result, check_value_size, nats};

/// One live capability cell: the cell and the KV revision that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsEntry {
    pub cell: Capability,
    pub revision: u64,
}

impl Bus {
    async fn caps_kv(&self) -> Result<ScopedKv<'_>> {
        // The probe key is one well-formed capability key (never a bare prefix: its
        // trailing dot makes an invalid subject the hub refuses).
        self.scoped_kv(KV_CAPS, "cap.probe").await
    }

    /// One capability cell, live.
    pub async fn caps_get(&self, key: &str) -> Result<Option<CapsEntry>> {
        Ok(self.caps_last(key).await?.0)
    }

    /// `key`'s live cell, if any, and the revision of its newest message, a purge
    /// marker included (0: no message at all): the compare-and-set revision for
    /// [`Bus::caps_update`] and [`Bus::caps_purge`], which a purged key keeps too
    /// (a cell re-set after an unset replaces the purge marker).
    pub async fn caps_last(&self, key: &str) -> Result<(Option<CapsEntry>, u64)> {
        let Some((seat, role)) = cap_key_parts(key) else {
            return Err(nats(key, "not a capability key"));
        };
        let kv = self.caps_kv().await?;
        match kv.get(key).await? {
            None => Ok((None, 0)),
            Some(m) if !is_put(&m) => Ok((None, m.sequence)),
            Some(m) => {
                let cell: Capability = decode(key, &m)?;
                cell.check()?;
                if cell.seat != seat || cell.role != role {
                    return Err(nats(key, "cell differs from its key"));
                }
                Ok((
                    Some(CapsEntry {
                        cell,
                        revision: m.sequence,
                    }),
                    m.sequence,
                ))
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
    /// (PC-11). Returns the new revision.
    pub async fn caps_update(&self, cell: &Capability, revision: u64) -> Result<u64> {
        cell.check()?;
        let key = cap_key(&cell.seat, cell.role);
        let payload = encode(&key, cell)?;
        let kv = self.caps_kv().await?;
        kv.update(&key, Publish::build().payload(payload.into()), revision)
            .await
    }

    /// Delete a cell and its history, compare-and-set on `revision`: another
    /// writer's change makes this fail with [`BusError::Conflict`]. Returns the
    /// revision of the delete.
    pub async fn caps_purge(&self, key: &str, revision: u64) -> Result<u64> {
        if cap_key_parts(key).is_none() {
            return Err(nats(key, "not a capability key"));
        }
        self.caps_kv().await?.purge_at(key, revision).await
    }

    /// One live pending-decision record: its value and revision.
    pub async fn caps_pending_get(&self, key: &str) -> Result<Option<(String, u64)>> {
        if pending_key_parts(key).is_none() {
            return Err(nats(key, "not a pending-decision key"));
        }
        let kv = self.caps_kv().await?;
        match kv.get(key).await?.filter(is_put) {
            None => Ok(None),
            Some(m) => {
                let value = String::from_utf8(m.payload.to_vec())
                    .map_err(|_| nats(key, "the pending decision is not UTF-8"))?;
                if value.trim() != value || value.is_empty() || value.chars().any(char::is_control)
                {
                    return Err(nats(key, "the pending decision is not one line"));
                }
                Ok(Some((value, m.sequence)))
            }
        }
    }

    /// Persist one pending decision: the writer's broker-authorised proof that a
    /// capability decision was made. A live record is [`BusError::Conflict`]; a
    /// cleared one (its purge marker kept) is replaced, so a new decision with the
    /// same operation identity stands on its own.
    pub async fn caps_pending_put(&self, key: &str, value: &str) -> Result<u64> {
        check_pending(key, value)?;
        let kv = self.caps_kv().await?;
        match kv.get(key).await? {
            None => {
                kv.update(
                    key,
                    Publish::build().payload(value.as_bytes().to_vec().into()),
                    0,
                )
                .await
            }
            Some(m) if is_put(&m) => Err(BusError::Conflict {
                key: key.to_string(),
                expected: 0,
            }),
            Some(m) => {
                // A cleared record keeps its purge marker: the new decision replaces it.
                kv.update(
                    key,
                    Publish::build().payload(value.as_bytes().to_vec().into()),
                    m.sequence,
                )
                .await
            }
        }
    }

    /// Rewrite one live pending record at its revision, value unchanged: a
    /// broker-authorised write a recovery makes before it publishes anything, so a
    /// denied caller changes no record.
    pub async fn caps_pending_update(&self, key: &str, value: &str, revision: u64) -> Result<u64> {
        check_pending(key, value)?;
        let kv = self.caps_kv().await?;
        kv.update(
            key,
            Publish::build().payload(value.as_bytes().to_vec().into()),
            revision,
        )
        .await
    }

    /// Remove one pending-decision record; an absent one succeeds.
    pub async fn caps_pending_del(&self, key: &str) -> Result<()> {
        if pending_key_parts(key).is_none() {
            return Err(nats(key, "not a pending-decision key"));
        }
        let kv = self.caps_kv().await?;
        match kv.get(key).await?.filter(is_put) {
            None => Ok(()),
            Some(m) => {
                kv.purge_at(key, m.sequence).await?;
                Ok(())
            }
        }
    }

    /// Every live pending decision on one cell, `(key, value)` in key order.
    pub async fn caps_pendings(&self, seat: &Seat, role: Role) -> Result<Vec<(String, String)>> {
        let prefix = pending_cell_prefix(seat, role);
        let kv = self.caps_kv().await?;
        let mut out = Vec::new();
        for rest in kv.keys(&prefix).await? {
            let key = format!("{prefix}{rest}");
            if let Some((value, _)) = self.caps_pending_get(&key).await? {
                out.push((key, value));
            }
        }
        out.sort();
        Ok(out)
    }
}

fn check_pending(key: &str, value: &str) -> Result<()> {
    if pending_key_parts(key).is_none() {
        return Err(nats(key, "not a pending-decision key"));
    }
    if value.trim() != value || value.is_empty() || value.chars().any(char::is_control) {
        return Err(nats(key, "the pending decision is not one line"));
    }
    check_value_size(key, value.len())?;
    Ok(())
}

fn encode(key: &str, value: &impl Serialize) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(value).map_err(|e| nats(key, e))?;
    check_value_size(key, payload.len())?;
    Ok(payload)
}

fn decode<T: DeserializeOwned>(key: &str, m: &StreamMessage) -> Result<T> {
    serde_json::from_slice(&m.payload).map_err(|e| nats(key, e))
}
