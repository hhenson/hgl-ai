//! Settlement of a finished delivery. A receipt can complete fan-out, but
//! must never go back through admission, verdict, event or run publication.

use super::{BuildJob, Bus, Delivery, Lane, Seat, Summary, store, transient};
use store::{ReceiptGeneration, StoreError};

pub(super) enum Settlement {
    Ack,
    Retry,
    Lost(String),
}

impl Settlement {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Retry, _) | (_, Self::Retry) => Self::Retry,
            (Self::Lost(a), Self::Lost(b)) => Self::Lost(format!("{a}, {b}")),
            (Self::Ack, status) | (status, Self::Ack) => status,
        }
    }

    // A handover or a full queue can cause any number of deliveries before
    // the first send. Only a definitive failure can establish a loss.
    fn receipt_error(seq: u64, to: &Seat, e: StoreError) -> Self {
        let reason = format!("receipt for {to} failed");
        tracing::warn!(seq, "{reason}: {e}");
        if transient(&e) {
            Self::Retry
        } else {
            Self::Lost(reason)
        }
    }
}

/// One bounded diagnostic per lane, independent of run retention and local
/// disk space. Do not depend on the very grant that refused a receipt.
pub(super) async fn record_loss(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    d: &Delivery,
    reason: &str,
) {
    tracing::error!(builder = %lane.label, build = %job.id, seq = d.seq, "terminating build delivery: {reason}");
    let loss = serde_json::json!({
        "id": job.id, "delivery": d.seq, "delivered": d.delivered,
        "reply_to": job.reply_to, "notify": job.notify, "reason": reason,
    });
    let key = format!("completion.loss.{}", lane.label);
    if let Err(e) = bus.build_put(&key, loss.to_string().as_bytes()).await {
        tracing::error!(seq = d.seq, "recording build delivery loss: {e}");
    }
}

pub(super) async fn retained(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    seq: u64,
    to: &Seat,
) -> Result<Option<Summary>, StoreError> {
    let id = ReceiptGeneration::Delivery(seq).message_id(to);
    let retained = if job.is_full_suite() {
        bus.retained_note_on(&to.builder_subject(), seq, &id)
            .await?
    } else {
        bus.retained_note(Some(to), seq, &id).await?
    };
    let Some(r) = retained else {
        return Ok(None);
    };
    // Protected subjects passed the bus's builder check. Before signing a
    // legacy copy, verify that this builder signed the original. A shared
    // token hub has no individual signers and can only relay ordinary notes.
    if r.subject == to.subject()
        && let Some(key) = bus.nkey_public()
        && bus.signed_note(r.seq, &[key]).await?.as_ref() != Some(&r.note)
    {
        return Err(StoreError::Other("not this builder's signature".into()));
    }
    let s = store::parse_receipt(&r.note, &job.id)?;
    if r.seq <= seq
        || (r.subject != to.builder_subject() && r.subject != to.subject())
        || r.note.recipient != *to
        || r.note.sender != lane.inbox
        || job.check(&r.note).is_err()
        || !s.status.is_final()
        || !s.builder_job
        || s.host != lane.label
        || s.repo != job.repo
        || s.head.as_ref() != Some(&job.head)
        || s.base != job.base
        || s.worktree != job.worktree
        || s.issue.unwrap_or_default() != job.issue
        || s.requester.as_deref() != Some(&job.requester)
    {
        return Err(StoreError::Other("receipt does not match delivery".into()));
    }
    Ok(Some(s))
}

/// Inspect both destinations before deciding. Either copy can survive a
/// partial send. Never recreate logs or trust a mutable run row as a result.
pub(super) async fn recover(publisher: &impl super::publication::Publisher) -> Settlement {
    let job = publisher.job();
    let seq = publisher.sequence();
    let mut status = Settlement::Ack;
    let mut source = None;
    let mut missing = Vec::new();
    for to in std::iter::once(&job.reply_to).chain(&job.notify) {
        match publisher.retained(to).await {
            Ok(Some(s)) => source = Some(s),
            Ok(None) => missing.push(to),
            Err(e) if transient(&e) => return Settlement::Retry,
            // A rejected copy cannot authorize a relay. Keep its loss and
            // still inspect the other recipient for a missing receipt.
            Err(e) => status = status.combine(Settlement::receipt_error(seq, to, e)),
        }
    }
    if missing.is_empty() {
        return status;
    }
    // A crash between the final run CAS and the first receipt leaves only
    // the builder's delivery-bound completion as authority for both sends.
    let relay = source.is_some();
    let s = match source {
        Some(s) => s,
        None => match publisher.completion().await {
            Ok(Some(s)) => s,
            Ok(None) => {
                return status.combine(Settlement::Lost(
                    "no saved result or matching receipt".into(),
                ));
            }
            Err(e) => return status.combine(Settlement::receipt_error(seq, missing[0], e)),
        },
    };
    for to in missing {
        match publisher.send(to, &s, relay).await {
            Ok(true) => {}
            Ok(false) => return status,
            Err(e) if transient(&e) => return Settlement::Retry,
            Err(e) => {
                status = status.combine(Settlement::receipt_error(seq, to, e));
                continue;
            }
        }
        // A duplicate publish ACK alone cannot prove the recipient got the
        // receipt. The broker deduplicates IDs across the entire stream.
        match publisher.retained(to).await {
            Ok(Some(copy)) if copy == s => {}
            Ok(_) => {
                status = status.combine(Settlement::Lost(format!(
                    "missing or conflicting receipt for {to}"
                )))
            }
            Err(e) if transient(&e) => return Settlement::Retry,
            Err(e) => status = status.combine(Settlement::receipt_error(seq, to, e)),
        }
    }
    status
}

#[cfg(test)]
#[test]
fn only_a_definitive_receipt_failure_is_a_loss() {
    let seat = Seat::new("w5").unwrap();
    let classify = |e| Settlement::receipt_error(42, &seat, e);
    let reconnect = hgl_ai_bus::BusError::Nats("reconnecting".into());
    assert!(matches!(classify(reconnect.into()), Settlement::Retry));
    assert!(matches!(
        classify(StoreError::Other("invalid".into())),
        Settlement::Lost(_)
    ));
}
