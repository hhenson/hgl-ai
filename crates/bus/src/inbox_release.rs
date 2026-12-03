//! Durable, authenticated release decisions and pending termination notices for a
//! headless controller's bridge (hgl-ai#764).
//!
//! Stored in `HGL_STATE` under `inbox.release.>`, writable only by the
//! `controller-bridge` hub role (and admin) in both NKey install layouts, and always
//! signed with an isolated Ed25519 NKey (including on legacy shared-token hubs).
//!
//! - [`inbox_release_key`] (`inbox.release.<seat>`) holds the compact decision and
//!   pending-notice index, fenced by [`ReleaseFence`] and updated with JetStream
//!   compare-and-set (`expected_last_subject_sequence`).
//! - [`inbox_release_notice_slot_key`] (`inbox.release.<seat>.n.<slot>`) holds one signed
//!   [`PendingNotice`] body per reusable slot so large dead-letter bodies never push the
//!   index over the KV value limit, and completed slots are purged via subject rollup
//!   (`KV-Operation: PURGE`, `Nats-Rollup: sub`) to immediately reclaim payload storage.
//!
//! An unsigned, tampered, wrong-seat or wrong-key record is always ignored on read.

use std::collections::{BTreeMap, BTreeSet};

use async_nats::jetstream::context::Publish;
use chrono::{DateTime, Utc};
pub use hgl_ai_proto::inbox_release_notice_slot_key;
use hgl_ai_proto::{KV_STATE, Seat, TaskKey};
use nkeys::KeyPair;
use serde::{Deserialize, Serialize};

use crate::{Bus, BusError, Result, check_state_key, nats, screen::is_put};

const RELEASE_DOMAIN: &[u8] = b"hgl-ai inbox release v2\0";
const RELEASE_NOTICE_DOMAIN: &[u8] = b"hgl-ai inbox release notice v2\0";

/// Effective encoded envelope limit for `inbox.release.>` records, reserving 4 KiB under
/// [`crate::MAX_VALUE_BYTES`] for JetStream CAS headers (`Nats-Expected-Last-Subject-Sequence`),
/// `KV-Operation` / rollup headers, and wire framing so a broker CAS never exceeds
/// `max_value_size` / `max_msg_size`.
pub const RELEASE_VALUE_LIMIT: usize = crate::MAX_VALUE_BYTES - 4096;

/// Generate a fresh Ed25519 NKey user seed for isolated release signing.
pub fn generate_release_seed() -> String {
    KeyPair::new_user()
        .seed()
        .expect("fresh user keypair has seed")
}

/// The `HGL_STATE` key holding [`InboxRelease`] for `seat`.
pub fn inbox_release_key(seat: &Seat) -> String {
    format!("inbox.release.{seat}")
}

/// Identifies the seat lease generation that owns `inbox.release.<seat>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseFence {
    /// Monotonic generation incremented on every seat takeover (starts at 1).
    pub generation: u64,
    /// The `HGL_LOCKS` seat lease acquisition token owning this generation.
    pub lease_token: String,
}

/// What the seat's bridge decided for a handled delivery until the hub confirms its
/// acknowledgement or termination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ReleaseDecision {
    /// Acknowledge without running a turn again.
    Ack,
    /// Terminate, then send the dead-letter notice identified by `notice_id` (none for a
    /// dead letter of a dead letter).
    DeadLetter {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice_id: Option<String>,
    },
    /// Terminate, then send the cannot-start notice identified by `notice_id` once every
    /// delivery sharing it has been terminated.
    CannotStart { notice_id: String },
}

/// Why a pending notice is being sent after termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeReason {
    DeadLetter,
    CannotStart,
}

/// Compact metadata for a pending notice stored in [`InboxRelease`]; the full body lives
/// in its own signed KV record under [`inbox_release_notice_slot_key`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingNoticeMeta {
    /// Stable `Nats-Msg-Id` so retries across failures and restarts deduplicate on the hub.
    pub id: String,
    pub reason: NoticeReason,
    /// Reusable payload slot (`inbox.release.<seat>.n.<slot>`).
    #[serde(default)]
    pub slot: u64,
    /// Deliveries that must be terminated before this notice may be sent.
    #[serde(default)]
    pub wait_for: BTreeSet<u64>,
    /// Highest stream sequence among the deliveries reported by this notice; any prior
    /// publication of `id` in `HGL_NOTES` has sequence `> after_seq`.
    #[serde(default)]
    pub after_seq: u64,
    pub created_at: DateTime<Utc>,
}

/// A pending dead-letter or cannot-start notice, kept in its own signed KV slot across
/// termination and restart until the hub confirms its send with [`Self::id`] as
/// `Nats-Msg-Id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingNotice {
    /// Stable `Nats-Msg-Id` so retries across failures and restarts deduplicate on the hub.
    pub id: String,
    pub reason: NoticeReason,
    /// Deliveries that must be terminated before this notice may be sent.
    #[serde(default)]
    pub wait_for: BTreeSet<u64>,
    /// Highest stream sequence among the deliveries reported by this notice; any prior
    /// publication of `id` in `HGL_NOTES` has sequence `> after_seq`.
    #[serde(default)]
    pub after_seq: u64,
    pub from: Seat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskKey>,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

impl PendingNotice {
    pub fn meta(&self, slot: u64) -> PendingNoticeMeta {
        PendingNoticeMeta {
            id: self.id.clone(),
            reason: self.reason,
            slot,
            wait_for: self.wait_for.clone(),
            after_seq: self.after_seq,
            created_at: self.created_at,
        }
    }
}

/// One persisted release decision with the time it was decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseEntry {
    pub decision: ReleaseDecision,
    pub decided_at: DateTime<Utc>,
}

/// Durable release decisions and pending-notice index for one headless controller seat.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxRelease {
    /// Seat lease generation owning the current record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<ReleaseFence>,
    /// Stream sequence -> pending ack or terminate decision, kept until the hub confirms
    /// settlement.
    #[serde(default)]
    pub decisions: BTreeMap<u64, ReleaseEntry>,
    /// Notice ID -> pending dead-letter or cannot-start metadata, kept until send
    /// confirmation.
    #[serde(default)]
    pub notices: BTreeMap<String, PendingNoticeMeta>,
    /// Reusable payload slots whose notices finished (sent, reconciled or expired) and
    /// still need a `KV-Operation: PURGE` rollup to reclaim their payload history.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub purge_slots: BTreeSet<u64>,
}

impl InboxRelease {
    pub fn is_empty(&self) -> bool {
        self.decisions.is_empty() && self.notices.is_empty() && self.purge_slots.is_empty()
    }

    /// Look up the durable release decision for `seq`, checking explicit per-sequence
    /// `decisions` first and then any pending notice whose `wait_for` still lists `seq`
    /// (preserving multi-chunk `CannotStart` / `DeadLetter` group membership across
    /// restarts between chunks).
    pub fn decision_for(&self, seq: u64) -> Option<ReleaseDecision> {
        if let Some(entry) = self.decisions.get(&seq) {
            return Some(entry.decision.clone());
        }
        self.notices.values().find_map(|n| {
            n.wait_for.contains(&seq).then(|| match n.reason {
                NoticeReason::CannotStart => ReleaseDecision::CannotStart {
                    notice_id: n.id.clone(),
                },
                NoticeReason::DeadLetter => ReleaseDecision::DeadLetter {
                    notice_id: Some(n.id.clone()),
                },
            })
        })
    }

    /// Whether any sequence awaits settlement evidence (either in `decisions` or in any
    /// notice's `wait_for` set).
    pub fn has_pending_settlements(&self) -> bool {
        !self.decisions.is_empty() || self.notices.values().any(|n| !n.wait_for.is_empty())
    }

    /// Allocate the lowest reusable payload slot not currently held by a pending notice
    /// or waiting for purge.
    pub fn allocate_slot(&self) -> u64 {
        let mut used: BTreeSet<u64> = self.purge_slots.clone();
        for n in self.notices.values() {
            used.insert(n.slot);
        }
        let mut slot = 0u64;
        while used.contains(&slot) {
            slot += 1;
        }
        slot
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReleaseEnvelope {
    seat: Seat,
    payload: String,
    signer: String,
    signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NoticeEnvelope {
    seat: Seat,
    key: String,
    payload: String,
    signer: String,
    signature: String,
}

fn check_release_size(key: &str, len: usize) -> Result<()> {
    if len > RELEASE_VALUE_LIMIT {
        return Err(BusError::Nats(format!(
            "state {key} would be {len} bytes; the release limit is {RELEASE_VALUE_LIMIT}"
        )));
    }
    Ok(())
}

fn signed_index_bytes(seat: &Seat, payload: &str) -> Vec<u8> {
    [
        RELEASE_DOMAIN,
        seat.as_str().as_bytes(),
        b"\0",
        payload.as_bytes(),
    ]
    .concat()
}

fn signed_notice_bytes(seat: &Seat, key: &str, payload: &str) -> Vec<u8> {
    [
        RELEASE_NOTICE_DOMAIN,
        seat.as_str().as_bytes(),
        b"\0",
        key.as_bytes(),
        b"\0",
        payload.as_bytes(),
    ]
    .concat()
}

fn verify_sig(key: &KeyPair, expected_pub: &str, signer: &str, sig_hex: &str, data: &[u8]) -> bool {
    signer == expected_pub
        && sig_hex.len() == 128
        && hex::decode(sig_hex)
            .ok()
            .is_some_and(|sig| key.verify(data, &sig).is_ok())
}

fn encode_index_envelope(seat: &Seat, rec: &InboxRelease, signer: &KeyPair) -> Result<Vec<u8>> {
    let payload =
        serde_json::to_string(rec).map_err(|e| nats("encoding inbox release record", e))?;
    let sig = signer
        .sign(&signed_index_bytes(seat, &payload))
        .map_err(|_| BusError::Nats("cannot sign inbox release record".into()))?;
    let envelope = ReleaseEnvelope {
        seat: seat.clone(),
        payload,
        signer: signer.public_key(),
        signature: hex::encode(sig),
    };
    let bytes =
        serde_json::to_vec(&envelope).map_err(|e| nats("encoding inbox release envelope", e))?;
    check_release_size(&inbox_release_key(seat), bytes.len())?;
    Ok(bytes)
}

/// Exact encoded byte size of a signed [`InboxRelease`] envelope for `seat` (for chunking
/// large release batches within [`RELEASE_VALUE_LIMIT`]).
pub fn encoded_inbox_release_size(seat: &Seat, rec: &InboxRelease) -> Result<usize> {
    let payload =
        serde_json::to_string(rec).map_err(|e| nats("encoding inbox release record", e))?;
    // NKey user public keys are 56 ASCII bytes; Ed25519 signatures are 128 hex bytes.
    let envelope = ReleaseEnvelope {
        seat: seat.clone(),
        payload,
        signer: "U".repeat(56),
        signature: "0".repeat(128),
    };
    serde_json::to_vec(&envelope)
        .map(|b| b.len())
        .map_err(|e| nats("encoding inbox release envelope", e))
}

fn decode_index_envelope(
    seat: &Seat,
    raw: &[u8],
    expected_signer: &KeyPair,
) -> Option<InboxRelease> {
    let envelope: ReleaseEnvelope = match serde_json::from_slice(raw) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(%seat, "ignoring unreadable inbox release record: {e}");
            return None;
        }
    };
    if envelope.seat != *seat {
        tracing::warn!(
            %seat,
            recorded = %envelope.seat,
            "ignoring inbox release record for another seat"
        );
        return None;
    }
    let expected_pub = expected_signer.public_key();
    let data = signed_index_bytes(seat, &envelope.payload);
    if !verify_sig(
        expected_signer,
        &expected_pub,
        &envelope.signer,
        &envelope.signature,
        &data,
    ) {
        tracing::warn!(%seat, "ignoring unauthenticated inbox release record");
        return None;
    }
    match serde_json::from_str::<InboxRelease>(&envelope.payload) {
        Ok(rec) => Some(rec),
        Err(e) => {
            tracing::warn!(%seat, "ignoring malformed inbox release payload: {e}");
            None
        }
    }
}

fn encode_notice_envelope(
    seat: &Seat,
    key: &str,
    notice: &PendingNotice,
    signer: &KeyPair,
) -> Result<Vec<u8>> {
    let payload =
        serde_json::to_string(notice).map_err(|e| nats("encoding inbox release notice", e))?;
    let sig = signer
        .sign(&signed_notice_bytes(seat, key, &payload))
        .map_err(|_| BusError::Nats("cannot sign inbox release notice".into()))?;
    let envelope = NoticeEnvelope {
        seat: seat.clone(),
        key: key.to_string(),
        payload,
        signer: signer.public_key(),
        signature: hex::encode(sig),
    };
    let bytes = serde_json::to_vec(&envelope)
        .map_err(|e| nats("encoding inbox release notice envelope", e))?;
    check_release_size(key, bytes.len())?;
    Ok(bytes)
}

fn decode_notice_envelope(
    seat: &Seat,
    key: &str,
    notice_id: &str,
    raw: &[u8],
    expected_signer: &KeyPair,
) -> Option<PendingNotice> {
    let envelope: NoticeEnvelope = match serde_json::from_slice(raw) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(%seat, key, "ignoring unreadable inbox release notice: {e}");
            return None;
        }
    };
    if envelope.seat != *seat || envelope.key != key {
        tracing::warn!(
            %seat,
            key,
            recorded_seat = %envelope.seat,
            recorded_key = %envelope.key,
            "ignoring inbox release notice for another seat or key"
        );
        return None;
    }
    let expected_pub = expected_signer.public_key();
    let data = signed_notice_bytes(seat, key, &envelope.payload);
    if !verify_sig(
        expected_signer,
        &expected_pub,
        &envelope.signer,
        &envelope.signature,
        &data,
    ) {
        tracing::warn!(%seat, key, "ignoring unauthenticated inbox release notice");
        return None;
    }
    match serde_json::from_str::<PendingNotice>(&envelope.payload) {
        Ok(notice) if notice.id == notice_id => Some(notice),
        Ok(notice) => {
            tracing::warn!(
                %seat,
                key,
                expected = notice_id,
                actual = %notice.id,
                "ignoring inbox release notice with mismatched id"
            );
            None
        }
        Err(e) => {
            tracing::warn!(%seat, key, "ignoring malformed inbox release notice payload: {e}");
            None
        }
    }
}

impl Bus {
    /// Attach an isolated bridge-only release identity from `[controller] credential_file`
    /// (hgl-ai#764). On NKey hubs this opens a separate `controller-bridge` connection
    /// whose public key must differ from this connection's key. On legacy shared-token
    /// hubs this attaches an isolated Ed25519 NKey signer so release records remain
    /// cryptographically authenticated and separate from turn credentials.
    pub async fn with_release_credential(
        self,
        hub_url: &str,
        cred: Option<crate::Credential>,
    ) -> Result<Self> {
        let Some(cred) = cred else {
            return Err(BusError::Nats(
                "controller.credential_file must hold an isolated NKey credential".into(),
            ));
        };
        let kp = cred.nkey_keypair()?.ok_or_else(|| {
            BusError::Nats("controller.credential_file must hold an NKey credential".into())
        })?;
        if self.uses_nkey() {
            if cred.role() != Some("controller-bridge") {
                return Err(BusError::Nats(
                    "controller.credential_file needs a controller-bridge NKey hub credential"
                        .into(),
                ));
            }
            if self.nkey_public().as_deref() == Some(kp.public_key().as_str()) {
                return Err(BusError::Nats(
                    "controller.credential_file must be isolated from the bridge's ordinary hub NKey"
                        .into(),
                ));
            }
            let authority = Bus::connect_with(hub_url, Some(cred)).await?;
            Ok(self.with_release_authority(authority))
        } else {
            if !matches!(cred.role(), None | Some("controller-bridge")) {
                return Err(BusError::Nats(
                    "controller.credential_file cannot reuse a non-controller-bridge hub role"
                        .into(),
                ));
            }
            Ok(self.with_release_signer(kp))
        }
    }

    /// Attach an isolated Ed25519 NKey signer from its seed string (for legacy
    /// shared-token hubs and tests).
    pub fn with_release_signer_seed(self, seed: &str) -> Result<Self> {
        let kp = KeyPair::from_seed(seed)
            .map_err(|_| BusError::Nats("invalid release signer NKey seed".into()))?;
        Ok(self.with_release_signer(kp))
    }

    /// Resolve the transport `Bus` and required Ed25519 release signer. Never falls back
    /// to an unsigned connection.
    fn release_channel(&self) -> Result<(&Bus, &KeyPair)> {
        if let Some(authority) = self.release_authority.as_deref() {
            let signer = authority
                .release_signer
                .as_deref()
                .or(authority.note_signer.as_deref())
                .ok_or_else(|| {
                    BusError::Nats("release authority connection requires an NKey signer".into())
                })?;
            return Ok((authority, signer));
        }
        if let Some(signer) = self.release_signer.as_deref() {
            return Ok((self, signer));
        }
        if let Some(signer) = self.note_signer.as_deref() {
            return Ok((self, signer));
        }
        Err(BusError::Nats(
            "inbox release decisions require an isolated NKey release signer".into(),
        ))
    }

    /// Compare-and-set update of `inbox.release.<seat>` at `expected_revision` (0 means
    /// the key does not exist yet). Returns the new KV revision, or [`BusError::Conflict`]
    /// if another writer updated the record first.
    pub async fn inbox_release_update(
        &self,
        seat: &Seat,
        rec: &InboxRelease,
        expected_revision: u64,
    ) -> Result<u64> {
        let (target, signer) = self.release_channel()?;
        let key = inbox_release_key(seat);
        check_state_key(&key)?;
        let bytes = encode_index_envelope(seat, rec, signer)?;
        target
            .scoped_kv(KV_STATE, &key)
            .await?
            .update(
                &key,
                Publish::build().payload(bytes.into()),
                expected_revision,
            )
            .await
    }

    /// Read and authenticate the persisted release index for `seat` together with its
    /// current KV revision (`0` when absent). An unreadable, deleted or unauthenticated
    /// entry returns an empty [`InboxRelease`] with the existing KV revision so a fenced
    /// CAS write can safely replace it.
    pub async fn inbox_release_get(&self, seat: &Seat) -> Result<(InboxRelease, u64)> {
        let (target, signer) = self.release_channel()?;
        let key = inbox_release_key(seat);
        check_state_key(&key)?;
        let Some(m) = target.scoped_kv(KV_STATE, &key).await?.get(&key).await? else {
            return Ok((InboxRelease::default(), 0));
        };
        let rev = m.sequence;
        if !is_put(&m) {
            return Ok((InboxRelease::default(), rev));
        }
        let rec = decode_index_envelope(seat, &m.payload, signer).unwrap_or_default();
        Ok((rec, rev))
    }

    /// Persist one signed pending notice payload under `inbox.release.<seat>.n.<slot>`.
    pub async fn inbox_release_notice_put(
        &self,
        seat: &Seat,
        slot: u64,
        notice: &PendingNotice,
    ) -> Result<u64> {
        let (target, signer) = self.release_channel()?;
        let key = inbox_release_notice_slot_key(seat, slot);
        check_state_key(&key)?;
        let bytes = encode_notice_envelope(seat, &key, notice, signer)?;
        target
            .scoped_kv(KV_STATE, &key)
            .await?
            .put(&key, bytes)
            .await
    }

    /// Read and authenticate one persisted pending notice payload from `slot`.
    pub async fn inbox_release_notice_get(
        &self,
        seat: &Seat,
        slot: u64,
        notice_id: &str,
    ) -> Result<Option<PendingNotice>> {
        let (target, signer) = self.release_channel()?;
        let key = inbox_release_notice_slot_key(seat, slot);
        check_state_key(&key)?;
        let Some(m) = target
            .scoped_kv(KV_STATE, &key)
            .await?
            .get(&key)
            .await?
            .filter(is_put)
        else {
            return Ok(None);
        };
        Ok(decode_notice_envelope(
            seat, &key, notice_id, &m.payload, signer,
        ))
    }

    /// Whether `inbox.release.<seat>.n.<slot>` currently holds a live (unpurged) entry.
    pub async fn inbox_release_notice_has_live(&self, seat: &Seat, slot: u64) -> Result<bool> {
        let (target, _signer) = self.release_channel()?;
        let key = inbox_release_notice_slot_key(seat, slot);
        check_state_key(&key)?;
        Ok(target
            .scoped_kv(KV_STATE, &key)
            .await?
            .get(&key)
            .await?
            .is_some_and(|m| is_put(&m)))
    }

    /// Purge one persisted pending notice payload slot via subject rollup, immediately
    /// reclaiming its payload history from `KV_HGL_STATE`.
    pub async fn inbox_release_notice_purge(&self, seat: &Seat, slot: u64) -> Result<()> {
        let (target, _signer) = self.release_channel()?;
        let key = inbox_release_notice_slot_key(seat, slot);
        check_state_key(&key)?;
        target.scoped_kv(KV_STATE, &key).await?.purge(&key).await?;
        Ok(())
    }

    /// Highest stream sequence guaranteed already settled (acked or terminated) on
    /// `seat`'s durable inbox consumer, if the consumer exists.
    pub async fn inbox_settled_through(&self, seat: &Seat) -> Result<Option<u64>> {
        let (_, info) = self.inbox_consumer(seat).await?;
        Ok(info.map(|i| i.ack_floor.stream_sequence))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_notices(seat: &Seat) -> (PendingNotice, PendingNotice) {
        let now = DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::seconds(1_700_000_000);
        let dead_id = hgl_ai_proto::dead_letter_notice_id(seat, 10);
        let cannot_id = hgl_ai_proto::cannot_start_notice_id(seat, &[12, 11]);
        let dead = PendingNotice {
            id: dead_id,
            reason: NoticeReason::DeadLetter,
            wait_for: [10].into(),
            after_seq: 10,
            from: seat.clone(),
            task: Some(TaskKey {
                repo: "demo".into(),
                issue: 7,
            }),
            body: "[bridge] Dead letter: ...".into(),
            created_at: now,
        };
        let cannot = PendingNotice {
            id: cannot_id,
            reason: NoticeReason::CannotStart,
            wait_for: [11, 12].into(),
            after_seq: 12,
            from: seat.clone(),
            task: None,
            body: "[bridge] host/controller: cannot start...".into(),
            created_at: now,
        };
        (dead, cannot)
    }

    fn sample_record(seat: &Seat) -> InboxRelease {
        let now = DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::seconds(1_700_000_000);
        let (dead, cannot) = sample_notices(seat);
        InboxRelease {
            fence: Some(ReleaseFence {
                generation: 3,
                lease_token: "0123456789abcdef0123456789abcdef".into(),
            }),
            decisions: [
                (
                    9,
                    ReleaseEntry {
                        decision: ReleaseDecision::Ack,
                        decided_at: now,
                    },
                ),
                (
                    10,
                    ReleaseEntry {
                        decision: ReleaseDecision::DeadLetter {
                            notice_id: Some(dead.id.clone()),
                        },
                        decided_at: now,
                    },
                ),
                (
                    11,
                    ReleaseEntry {
                        decision: ReleaseDecision::CannotStart {
                            notice_id: cannot.id.clone(),
                        },
                        decided_at: now,
                    },
                ),
            ]
            .into(),
            notices: [
                (dead.id.clone(), dead.meta(0)),
                (cannot.id.clone(), cannot.meta(1)),
            ]
            .into(),
            purge_slots: Default::default(),
        }
    }

    #[test]
    fn signed_release_record_round_trips_and_rejects_forgery() {
        let seat = Seat::new("controller").unwrap();
        let other_seat = Seat::new("other").unwrap();
        let key = KeyPair::new_user();
        let attacker = KeyPair::new_user();
        let key_name = inbox_release_key(&seat);
        assert_eq!(key_name, "inbox.release.controller");
        check_state_key(&key_name).unwrap();

        let rec = sample_record(&seat);
        assert_eq!(
            rec.decision_for(12),
            Some(ReleaseDecision::CannotStart {
                notice_id: hgl_ai_proto::cannot_start_notice_id(&seat, &[11, 12]),
            }),
            "group member in wait_for resolves even without an explicit decisions entry"
        );
        assert_eq!(rec.allocate_slot(), 2);

        let signed = encode_index_envelope(&seat, &rec, &key).unwrap();
        assert_eq!(
            encoded_inbox_release_size(&seat, &rec).unwrap(),
            signed.len()
        );
        assert_eq!(
            decode_index_envelope(&seat, &signed, &key),
            Some(rec.clone())
        );

        assert_eq!(decode_index_envelope(&other_seat, &signed, &key), None);
        assert_eq!(decode_index_envelope(&seat, &signed, &attacker), None);
        let forged = encode_index_envelope(&seat, &rec, &attacker).unwrap();
        assert_eq!(decode_index_envelope(&seat, &forged, &key), None);
        let unsigned = serde_json::to_vec(&serde_json::json!({
            "seat": seat,
            "payload": serde_json::to_string(&rec).unwrap(),
        }))
        .unwrap();
        assert_eq!(decode_index_envelope(&seat, &unsigned, &key), None);
        let mut env: ReleaseEnvelope = serde_json::from_slice(&signed).unwrap();
        env.payload.push(' ');
        let tampered = serde_json::to_vec(&env).unwrap();
        assert_eq!(decode_index_envelope(&seat, &tampered, &key), None);
    }

    #[test]
    fn signed_notice_payload_round_trips_and_rejects_forgery() {
        let seat = Seat::new("controller").unwrap();
        let other_seat = Seat::new("other").unwrap();
        let key = KeyPair::new_user();
        let attacker = KeyPair::new_user();
        let (dead, cannot) = sample_notices(&seat);
        let key_name = inbox_release_notice_slot_key(&seat, 0);
        assert_eq!(key_name, "inbox.release.controller.n.0");
        check_state_key(&key_name).unwrap();

        let signed = encode_notice_envelope(&seat, &key_name, &dead, &key).unwrap();
        assert_eq!(
            decode_notice_envelope(&seat, &key_name, &dead.id, &signed, &key),
            Some(dead.clone())
        );
        assert_eq!(
            decode_notice_envelope(&other_seat, &key_name, &dead.id, &signed, &key),
            None
        );
        assert_eq!(
            decode_notice_envelope(
                &seat,
                &inbox_release_notice_slot_key(&seat, 1),
                &dead.id,
                &signed,
                &key
            ),
            None
        );
        assert_eq!(
            decode_notice_envelope(&seat, &key_name, &cannot.id, &signed, &key),
            None
        );
        assert_eq!(
            decode_notice_envelope(&seat, &key_name, &dead.id, &signed, &attacker),
            None
        );
        let mut env: NoticeEnvelope = serde_json::from_slice(&signed).unwrap();
        env.payload.push(' ');
        let tampered = serde_json::to_vec(&env).unwrap();
        assert_eq!(
            decode_notice_envelope(&seat, &key_name, &dead.id, &tampered, &key),
            None
        );
    }

    #[test]
    fn notice_ids_are_stable_distinct_and_bounded() {
        let seat = Seat::new("controller").unwrap();
        let dl = hgl_ai_proto::dead_letter_notice_id(&seat, 7);
        let cs = hgl_ai_proto::cannot_start_notice_id(&seat, &[7]);
        assert_ne!(dl, cs);
        assert_eq!(
            hgl_ai_proto::cannot_start_notice_id(&seat, &[9, 7, 9]),
            hgl_ai_proto::cannot_start_notice_id(&seat, &[7, 9])
        );
        let many: Vec<u64> = (1_000_000..1_000_030).collect();
        let id = hgl_ai_proto::cannot_start_notice_id(&seat, &many);
        assert!(id.starts_with("cannot-start/controller/h-"), "{id}");
        assert!(id.len() < 80, "{id}");
        assert_eq!(id, hgl_ai_proto::cannot_start_notice_id(&seat, &many));
    }
}
