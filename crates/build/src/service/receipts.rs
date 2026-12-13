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

async fn retained(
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
pub(super) async fn recover(bus: &Bus, lane: &Lane, job: &BuildJob, seq: u64) -> Settlement {
    let mut source = None;
    let mut missing = None;
    for to in std::iter::once(&job.reply_to).chain(&job.notify) {
        match retained(bus, lane, job, seq, to).await {
            Ok(Some(s)) => source = Some(s),
            Ok(None) => missing = Some(to),
            Err(e) => return Settlement::receipt_error(seq, to, e),
        }
    }
    let Some(to) = missing else {
        return Settlement::Ack;
    };
    let Some(s) = source else {
        return Settlement::Lost("no saved result or matching receipt".into());
    };
    match crate::request::owns_delivery(bus, job, &lane.label, seq).await {
        Ok(true) => {}
        Ok(false) => return Settlement::Ack,
        Err(e) => return Settlement::receipt_error(seq, to, e),
    }
    if let Err(e) = store::relay_receipt(bus, &lane.inbox, to, &s, job.issue, seq).await {
        return Settlement::receipt_error(seq, to, e);
    }
    // A duplicate publish ACK alone cannot prove the recipient got the
    // receipt. The broker deduplicates IDs across the entire stream.
    match retained(bus, lane, job, seq, to).await {
        Ok(Some(copy)) if copy == s => Settlement::Ack,
        Ok(_) => Settlement::Lost(format!("missing or conflicting receipt for {to}")),
        Err(e) => Settlement::receipt_error(seq, to, e),
    }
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
