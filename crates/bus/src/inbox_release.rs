//! Durable, authenticated release decisions and pending termination notices for a
//! headless controller's bridge (hgl-ai#764).
//!
//! Stored in `HGL_STATE` under [`inbox_release_key`], writable only by the
//! `controller-bridge` hub role (and admin) in both install layouts, and signed with
//! the authority's NKey when connected via NKey. An unauthenticated, tampered or
//! wrong-seat record is ignored on read.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_proto::{KV_STATE, Seat, TaskKey};
use nkeys::KeyPair;
use serde::{Deserialize, Serialize};

use crate::{Bus, BusError, Result, check_state_key, check_value_size, nats, screen::is_put};

const RELEASE_DOMAIN: &[u8] = b"hgl-ai inbox release v1\0";

/// The `HGL_STATE` key holding [`InboxRelease`] for `seat`.
pub fn inbox_release_key(seat: &Seat) -> String {
    format!("inbox.release.{seat}")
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

/// A pending dead-letter or cannot-start notice, kept across termination and restart
/// until the hub confirms its send with [`Self::id`] as `Nats-Msg-Id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingNotice {
    /// Stable `Nats-Msg-Id` so retries across failures and restarts deduplicate on the hub.
    pub id: String,
    pub reason: NoticeReason,
    /// Deliveries that must be terminated before this notice may be sent.
    #[serde(default)]
    pub wait_for: BTreeSet<u64>,
    pub from: Seat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskKey>,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

/// One persisted release decision with the time it was decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseEntry {
    pub decision: ReleaseDecision,
    pub decided_at: DateTime<Utc>,
}

/// Durable release decisions and pending notices for one headless controller seat.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxRelease {
    /// Stream sequence -> pending ack or terminate decision, kept until the hub confirms
    /// settlement.
    #[serde(default)]
    pub decisions: BTreeMap<u64, ReleaseEntry>,
    /// Notice ID -> pending dead-letter or cannot-start notice, kept until send
    /// confirmation.
    #[serde(default)]
    pub notices: BTreeMap<String, PendingNotice>,
}

impl InboxRelease {
    pub fn is_empty(&self) -> bool {
        self.decisions.is_empty() && self.notices.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReleaseEnvelope {
    seat: Seat,
    payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
}

fn signed_bytes(seat: &Seat, payload: &str) -> Vec<u8> {
    [
        RELEASE_DOMAIN,
        seat.as_str().as_bytes(),
        b"\0",
        payload.as_bytes(),
    ]
    .concat()
}

fn encode_envelope(seat: &Seat, rec: &InboxRelease, signer: Option<&KeyPair>) -> Result<Vec<u8>> {
    let payload =
        serde_json::to_string(rec).map_err(|e| nats("encoding inbox release record", e))?;
    let (signer, signature) = match signer {
        Some(key) => {
            let sig = key
                .sign(&signed_bytes(seat, &payload))
                .map_err(|_| BusError::Nats("cannot sign inbox release record".into()))?;
            (Some(key.public_key()), Some(hex::encode(sig)))
        }
        None => (None, None),
    };
    let envelope = ReleaseEnvelope {
        seat: seat.clone(),
        payload,
        signer,
        signature,
    };
    let bytes =
        serde_json::to_vec(&envelope).map_err(|e| nats("encoding inbox release envelope", e))?;
    check_value_size(&inbox_release_key(seat), bytes.len())?;
    Ok(bytes)
}

fn decode_envelope(
    seat: &Seat,
    raw: &[u8],
    expected_signer: Option<&KeyPair>,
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
    match expected_signer {
        Some(key) => {
            let expected_pub = key.public_key();
            let valid = envelope.signer.as_deref() == Some(expected_pub.as_str())
                && envelope
                    .signature
                    .as_deref()
                    .filter(|s| s.len() == 128)
                    .and_then(|s| hex::decode(s).ok())
                    .is_some_and(|sig| {
                        key.verify(&signed_bytes(seat, &envelope.payload), &sig)
                            .is_ok()
                    });
            if !valid {
                tracing::warn!(
                    %seat,
                    "ignoring unauthenticated inbox release record"
                );
                return None;
            }
        }
        None => {
            if envelope.signer.is_some() || envelope.signature.is_some() {
                tracing::warn!(
                    %seat,
                    "ignoring signed inbox release record on unauthenticated connection"
                );
                return None;
            }
        }
    }
    match serde_json::from_str::<InboxRelease>(&envelope.payload) {
        Ok(rec) => Some(rec),
        Err(e) => {
            tracing::warn!(%seat, "ignoring malformed inbox release payload: {e}");
            None
        }
    }
}

impl Bus {
    /// Persist `rec` for `seat` using the dedicated release authority when configured.
    pub async fn inbox_release_put(&self, seat: &Seat, rec: &InboxRelease) -> Result<()> {
        let target = self.release_authority.as_deref().unwrap_or(self);
        target.inbox_release_put_direct(seat, rec).await
    }

    async fn inbox_release_put_direct(&self, seat: &Seat, rec: &InboxRelease) -> Result<()> {
        let key = inbox_release_key(seat);
        check_state_key(&key)?;
        let bytes = encode_envelope(seat, rec, self.note_signer.as_deref())?;
        self.scoped_kv(KV_STATE, &key)
            .await?
            .put(&key, bytes)
            .await?;
        Ok(())
    }

    /// Read and authenticate the persisted release record for `seat`. An absent,
    /// unreadable or unauthenticated record returns an empty [`InboxRelease`].
    pub async fn inbox_release_get(&self, seat: &Seat) -> Result<InboxRelease> {
        let target = self.release_authority.as_deref().unwrap_or(self);
        target.inbox_release_get_direct(seat).await
    }

    async fn inbox_release_get_direct(&self, seat: &Seat) -> Result<InboxRelease> {
        let key = inbox_release_key(seat);
        check_state_key(&key)?;
        let Some(m) = self
            .scoped_kv(KV_STATE, &key)
            .await?
            .get(&key)
            .await?
            .filter(is_put)
        else {
            return Ok(InboxRelease::default());
        };
        Ok(decode_envelope(seat, &m.payload, self.note_signer.as_deref()).unwrap_or_default())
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

    fn sample_record(seat: &Seat) -> InboxRelease {
        let now = DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::seconds(1_700_000_000);
        let dead_id = hgl_ai_proto::dead_letter_notice_id(seat, 10);
        let cannot_id = hgl_ai_proto::cannot_start_notice_id(seat, &[12, 11]);
        InboxRelease {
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
                            notice_id: Some(dead_id.clone()),
                        },
                        decided_at: now,
                    },
                ),
                (
                    11,
                    ReleaseEntry {
                        decision: ReleaseDecision::CannotStart {
                            notice_id: cannot_id.clone(),
                        },
                        decided_at: now,
                    },
                ),
            ]
            .into(),
            notices: [
                (
                    dead_id.clone(),
                    PendingNotice {
                        id: dead_id,
                        reason: NoticeReason::DeadLetter,
                        wait_for: [10].into(),
                        from: seat.clone(),
                        task: Some(TaskKey {
                            repo: "demo".into(),
                            issue: 7,
                        }),
                        body: "[bridge] Dead letter: ...".into(),
                        created_at: now,
                    },
                ),
                (
                    cannot_id.clone(),
                    PendingNotice {
                        id: cannot_id,
                        reason: NoticeReason::CannotStart,
                        wait_for: [11, 12].into(),
                        from: seat.clone(),
                        task: None,
                        body: "[bridge] host/controller: cannot start...".into(),
                        created_at: now,
                    },
                ),
            ]
            .into(),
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
        let signed = encode_envelope(&seat, &rec, Some(&key)).unwrap();
        assert_eq!(
            decode_envelope(&seat, &signed, Some(&key)),
            Some(rec.clone())
        );

        // Wrong seat: rejected even with the same key.
        assert_eq!(decode_envelope(&other_seat, &signed, Some(&key)), None);
        // Wrong key: rejected.
        assert_eq!(decode_envelope(&seat, &signed, Some(&attacker)), None);
        // Forged signature by attacker: rejected by the real key.
        let forged = encode_envelope(&seat, &rec, Some(&attacker)).unwrap();
        assert_eq!(decode_envelope(&seat, &forged, Some(&key)), None);
        // Unsigned payload: rejected by an NKey authority.
        let unsigned = encode_envelope(&seat, &rec, None).unwrap();
        assert_eq!(decode_envelope(&seat, &unsigned, Some(&key)), None);
        // Unsigned payload accepted on a non-NKey (shared-token) connection.
        assert_eq!(decode_envelope(&seat, &unsigned, None), Some(rec.clone()));
        // Tampered payload: rejected.
        let mut env: ReleaseEnvelope = serde_json::from_slice(&signed).unwrap();
        env.payload.push(' ');
        let tampered = serde_json::to_vec(&env).unwrap();
        assert_eq!(decode_envelope(&seat, &tampered, Some(&key)), None);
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
