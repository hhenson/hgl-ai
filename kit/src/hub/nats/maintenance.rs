//! Administrator maintenance. Enable only where **all** bucket replacement,
//! including restore, takes the same lock. Ordinary hub clients cannot purge.

use std::num::NonZeroUsize;

use anyhow::{Result, ensure};
use async_nats::jetstream::{
    Context,
    context::ConsumerInfoErrorKind,
    message::StreamMessage,
    stream::{Config, RawMessageErrorKind, Stream},
};

use super::{bucket, consumer_name, is_put};
use crate::hub::{EVENTS, NOTES, check_kv_key, is_token, new_id};

/// A separate persistent stream excludes replacement even if maintenance
/// disconnects with a purge in flight. Never expire or steal this lock.
#[must_use]
pub struct BucketMaintenance<'a> {
    admin: &'a Context,
    unit: &'a str,
    lock: String,
    purging: bool,
}

pub enum History {
    Stuck,
    Evidence,
}

#[derive(Debug, Default)]
pub struct Page {
    /// Resume after this sequence. None ends a pass. Start the next at zero.
    pub after: Option<u64>,
    pub purged: u64,
}

impl<'a> BucketMaintenance<'a> {
    /// Take before reading any boundary or starting any replacement.
    pub async fn acquire(admin: &'a Context, unit: &'a str) -> Result<Self> {
        ensure!(is_token(unit), "invalid unit");
        let lock = format!("MAINT_{}", bucket(unit));
        // CREATE is idempotent for identical configurations. Give each
        // contender a distinct subject and verify which one won.
        let subject = format!("_maintenance.{}", new_id());
        let stream = admin
            .create_stream(Config {
                name: lock.clone(),
                subjects: vec![subject.clone()],
                ..Default::default()
            })
            .await?;
        ensure!(
            stream.cached_info().config.subjects == [subject],
            "maintenance busy"
        );
        Ok(Self {
            admin,
            unit,
            lock,
            purging: false,
        })
    }

    /// Release only after the server confirmed replacement. Cancellation or
    /// ambiguous completion requires administrator recovery, never Drop.
    pub async fn finish(self) -> Result<()> {
        ensure!(
            self.admin.delete_stream(self.lock).await?.success,
            "lock not released"
        );
        Ok(())
    }

    /// Inspect at most `limit` records and release after confirmed purges.
    /// The cursor only skips work. No boundary survives a change of lock.
    pub async fn reclaim(
        mut self,
        history: History,
        after: u64,
        limit: NonZeroUsize,
    ) -> Result<Page> {
        let page = self.scan(history, after, limit).await;
        // A read failure leaves nothing in flight. An unanswered purge may
        // still execute, so leave the lock for administrator recovery.
        if !self.purging {
            self.finish().await?;
        }
        page
    }

    async fn scan(&mut self, history: History, after: u64, limit: NonZeroUsize) -> Result<Page> {
        let bucket = bucket(self.unit);
        let stream = self.admin.get_stream(format!("KV_{bucket}")).await?;
        let prefix = format!("$KV.{bucket}.");
        let filter = match history {
            History::Stuck => format!("{prefix}stuck.*"),
            History::Evidence => {
                ensure!(self.unit == "coordinator", "wrong evidence bucket");
                format!("{prefix}evidence.*.*.*")
            }
        };
        let last = stream.cached_info().state.last_sequence;
        let mut page = Page::default();
        let mut cursor = after;
        for _ in 0..limit.get() {
            if cursor >= last {
                break;
            }
            let raw = match stream
                .get_first_raw_message_by_subject(&filter, cursor + 1)
                .await
            {
                Ok(raw) if raw.sequence <= last => raw,
                Ok(_) => {
                    page.after = None;
                    break;
                }
                Err(e) if e.kind() == RawMessageErrorKind::NoMessageFound => {
                    page.after = None;
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            ensure!(raw.sequence > cursor, "bucket cursor did not advance");
            cursor = raw.sequence;
            page.purged += self.trim(&stream, &prefix, raw).await?;
            page.after = (cursor < last).then_some(cursor);
        }
        Ok(page)
    }

    async fn trim(&mut self, stream: &Stream, prefix: &str, raw: StreamMessage) -> Result<u64> {
        let Some(key) = raw.subject.strip_prefix(prefix) else {
            return Ok(0);
        };
        check_kv_key(key)?;
        let before = if self.unit == "coordinator"
            && evidence_part(key)
            && raw
                .headers
                .get("KV-Operation")
                .is_some_and(|op| op.as_str() == "PURGE")
        {
            let Some(next) = raw.sequence.checked_add(1) else {
                return Ok(0);
            };
            next
        } else if let Some(id) = key.strip_prefix("stuck.")
            && crate::hub::is_id(id)
            && is_put(Some(&raw.headers))
            && let Some((identity, place)) = crate::service::past_delivery(id, &raw.payload)
            && matches!(place.stream.as_str(), EVENTS | NOTES)
        {
            let source = self.admin.get_stream(&place.stream).await?;
            let name = consumer_name(&identity, self.unit);
            let reader = match source.consumer_info(&name).await {
                Ok(info) => info,
                Err(e) if e.kind() == ConsumerInfoErrorKind::NotFound => return Ok(0),
                Err(e) => return Err(e.into()),
            };
            if reader.created > raw.time || reader.ack_floor.stream_sequence < place.seq {
                return Ok(0);
            }
            raw.sequence
        } else {
            return Ok(0);
        };
        // Detect an already broken maintenance protocol as well. Only the
        // lock excludes replacement between this check and STREAM.PURGE.
        let info = stream.cached_info();
        let current = stream.get_info().await?;
        ensure!(current.created == info.created, "bucket replaced");
        self.purging = true;
        let response = stream
            .purge()
            .filter(raw.subject.to_string())
            .sequence(before)
            .await?;
        self.purging = false;
        ensure!(response.success, "purge refused");
        Ok(response.purged)
    }
}

// The coordinator names each part by owner digest, base revision and content digest.
fn evidence_part(key: &str) -> bool {
    let digest =
        |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let mut parts = key.split('.');
    matches!((parts.next(), parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("evidence"), Some(owner), Some(base), Some(content), None)
        if digest(owner) && base.parse::<u64>().is_ok() && digest(content))
}

#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::testing::layout::{LaidOut, Layout};
    use crate::{Hub, ScriptedClock, hub::Draft};
    use futures::StreamExt;
    use serde_json::json;
    use std::sync::Arc;

    async fn start() -> LaidOut {
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        LaidOut::start(&layout, &["coordinator"]).await
    }

    const UNIT: &str = "coordinator";
    const STREAM: &str = "KV_doc_coordinator";
    const PREFIX: &str = "$KV.doc_coordinator.";

    #[tokio::test]
    async fn past_needs_settlement_and_keeps_a_later_write() {
        let server = start().await;
        let admin = server.admin();
        let hub = server
            .connect(UNIT, Arc::new(ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let mut events = hub
            .consume(UNIT, &["evt.coordinator.>".into()])
            .await
            .unwrap();
        hub.publish(Draft::new("evt.coordinator.jam", json!({})))
            .await
            .unwrap();
        let delivery = events.next().await.unwrap().unwrap();
        let message = delivery.message.as_ref().unwrap();
        let name = format!("doc.coordinator.stuck.{}", message.env.id);
        let held = |hold: &str| {
            json!({"hold":hold,"consumer":UNIT,"place":message.place,
            "message":message.to_json(),"why":"jam"})
        };
        let first = hub.doc_create(&name, held("stuck")).await.unwrap();
        let trying = hub.doc_update(&name, held("trying"), first).await.unwrap();
        let past = hub.doc_update(&name, held("past"), trying).await.unwrap();
        let stream = admin.get_stream(STREAM).await.unwrap();
        let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        assert_eq!(
            lock.reclaim(History::Stuck, 0, 3.try_into().unwrap())
                .await
                .unwrap()
                .purged,
            0
        );
        assert_eq!(stream.get_info().await.unwrap().state.messages, 3);
        delivery.ack().await.unwrap();
        let mut lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let raw = stream.get_raw_message(past.0).await.unwrap();
        let later = hub.doc_update(&name, json!("later"), past).await.unwrap();
        assert_eq!(lock.trim(&stream, PREFIX, raw).await.unwrap(), 2);
        lock.finish().await.unwrap();
        assert_eq!(stream.get_info().await.unwrap().state.messages, 2);
        assert!(hub.doc_get_at(&name, past).await.unwrap().is_some());
        assert_eq!(hub.doc_get(&name).await.unwrap().unwrap().revision, later);

        let mut lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let raw = stream.get_raw_message(past.0).await.unwrap();
        admin.delete_stream(STREAM).await.unwrap();
        let replacement = admin
            .create_stream(stream.cached_info().config.clone())
            .await
            .unwrap();
        let new = hub.doc_create(&name, json!("stuck")).await.unwrap();
        let next = hub.doc_update(&name, json!("trying"), new).await.unwrap();
        assert_eq!(
            hub.doc_update(&name, json!("different"), next)
                .await
                .unwrap(),
            past
        );
        assert!(lock.trim(&stream, PREFIX, raw).await.is_err());
        assert_eq!(replacement.get_info().await.unwrap().state.messages, 3);
        lock.finish().await.unwrap();
    }

    fn part(i: u64) -> String {
        format!("evidence.{:064x}.0.{i:064x}", 1)
    }

    #[tokio::test]
    async fn smaller_comparison_leaves_markers_until_bounded_maintenance() {
        let server = start().await;
        let admin = server.admin();
        let store = admin.get_key_value(bucket(UNIT)).await.unwrap();
        let stream = admin.get_stream(STREAM).await.unwrap();
        // A comparison shrinks from three parts to one.
        for i in 0..3 {
            store
                .put(part(i), vec![b'x'; 100_000].into())
                .await
                .unwrap();
        }
        for i in 1..3 {
            store.purge(part(i)).await.unwrap();
        }
        assert_eq!(stream.get_info().await.unwrap().state.messages, 3);
        store.purge("ordinary").await.unwrap();
        store.delete(part(3)).await.unwrap();
        let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let page = lock
            .reclaim(History::Evidence, 0, 2.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(page.purged, 1);
        assert_eq!(stream.get_info().await.unwrap().state.messages, 4);
        let mut lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let marker = store.entry(part(2)).await.unwrap().unwrap();
        let raw = stream.get_raw_message(marker.revision).await.unwrap();
        let new = store.put(part(2), "new".into()).await.unwrap();
        assert_eq!(lock.trim(&stream, PREFIX, raw).await.unwrap(), 1);
        lock.finish().await.unwrap();
        let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let end = lock
            .reclaim(
                History::Evidence,
                page.after.unwrap(),
                10.try_into().unwrap(),
            )
            .await
            .unwrap();
        assert_eq!((end.after, end.purged), (None, 0));
        assert_eq!(stream.get_info().await.unwrap().state.messages, 4);
        assert_eq!(store.entry(part(2)).await.unwrap().unwrap().revision, new);
        assert!(store.entry("ordinary").await.unwrap().is_some());
        assert!(store.entry(part(3)).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn replacement_cannot_take_the_lock_or_reuse_a_boundary() {
        let server = start().await;
        let admin = server.admin();
        let store = admin.get_key_value(bucket(UNIT)).await.unwrap();
        store.purge(part(1)).await.unwrap();
        let mut lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let stream = admin.get_stream(STREAM).await.unwrap();
        let raw = stream.get_raw_message(1).await.unwrap();
        assert!(BucketMaintenance::acquire(admin, UNIT).await.is_err());
        // Even a manual replacement before the final check is detected.
        admin.delete_stream(STREAM).await.unwrap();
        let replacement = admin
            .create_stream(stream.cached_info().config.clone())
            .await
            .unwrap();
        assert_eq!(
            store.put(part(1), "new".into()).await.unwrap(),
            raw.sequence
        );
        assert!(lock.trim(&stream, PREFIX, raw).await.is_err());
        assert_eq!(replacement.get_info().await.unwrap().state.messages, 1);
        lock.finish().await.unwrap();
    }
}
