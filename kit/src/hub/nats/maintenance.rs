//! Administrator maintenance. Enable only where **all** bucket replacement,
//! including restore, takes the same lock. Ordinary hub clients cannot purge.

use std::{num::NonZeroUsize, time::Duration};

use anyhow::{Result, ensure};
use async_nats::jetstream::{
    Context,
    context::ConsumerInfoErrorKind,
    message::StreamMessage,
    stream::{Config, RawMessageErrorKind, Stream},
};

use super::{bucket, consumer_name, is_put};
use crate::{
    Clock,
    hub::{EVENTS, NOTES, check_kv_key, is_token, new_id},
};

/// A separate persistent stream excludes replacement even if maintenance
/// disconnects with a purge in flight. Never expire or steal this lock.
#[must_use]
pub struct BucketMaintenance<'a> {
    admin: &'a Context,
    unit: &'a str,
    lock: String,
    purging: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum History {
    Stuck,
    Evidence,
}

/// Keys of the owner's bucket that are not used again once deleted, so that
/// their last `PURGE` marker has no later use. Apart from [`History`], which
/// callers match exhaustively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerMarkers {
    /// `pending.<request>`
    Pending,
    /// `doing.<thread>.<proposal>`
    Doing,
}

/// What one page looks at.
#[derive(Clone, Copy)]
enum Target {
    History(History),
    /// Markers written at `until`, in nanoseconds since the epoch, or before.
    Owner {
        markers: OwnerMarkers,
        until: i128,
    },
}

/// Bounds iteration only. Every purge uses a record read under the current lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    after: u64,
    last: u64,
}

#[derive(Debug, Default)]
pub struct Page {
    /// Pass back for the same unit and history. None ends this pass.
    pub next: Option<Cursor>,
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
    /// Start with None to fix the scan ceiling for the whole pass.
    pub async fn reclaim(
        self,
        history: History,
        cursor: Option<Cursor>,
        limit: NonZeroUsize,
    ) -> Result<Page> {
        self.page(Target::History(history), cursor, limit).await
    }

    /// As [`Self::reclaim`], for the owner's `PURGE` markers that are at least
    /// `min_age` old by `clock` and the last record of their key. Keep a cursor
    /// for each of the [`OwnerMarkers`]. A marker that is too young is passed
    /// over, and a later pass finds it.
    pub async fn reclaim_owner(
        self,
        markers: OwnerMarkers,
        min_age: Duration,
        clock: &dyn Clock,
        cursor: Option<Cursor>,
        limit: NonZeroUsize,
    ) -> Result<Page> {
        let now = clock.now();
        let now =
            i128::from(now.timestamp()) * 1_000_000_000 + i128::from(now.timestamp_subsec_nanos());
        // The longest Duration is below 2^95 nanoseconds.
        let until = now - min_age.as_nanos() as i128;
        self.page(Target::Owner { markers, until }, cursor, limit)
            .await
    }

    async fn page(
        mut self,
        target: Target,
        cursor: Option<Cursor>,
        limit: NonZeroUsize,
    ) -> Result<Page> {
        let page = self.scan(target, cursor, limit).await;
        // A read failure leaves nothing in flight. An unanswered purge may
        // still execute, so leave the lock for administrator recovery.
        if !self.purging {
            self.finish().await?;
        }
        page
    }

    async fn scan(
        &mut self,
        target: Target,
        cursor: Option<Cursor>,
        limit: NonZeroUsize,
    ) -> Result<Page> {
        let bucket = bucket(self.unit);
        let stream = self.admin.get_stream(format!("KV_{bucket}")).await?;
        let prefix = format!("$KV.{bucket}.");
        let filter = match target {
            Target::History(History::Stuck) => format!("{prefix}stuck.*"),
            Target::History(History::Evidence) => {
                ensure!(self.unit == "coordinator", "wrong evidence bucket");
                format!("{prefix}evidence.*.*.*")
            }
            Target::Owner { markers, .. } => {
                ensure!(self.unit == "owner", "wrong owner bucket");
                match markers {
                    OwnerMarkers::Pending => format!("{prefix}pending.*"),
                    OwnerMarkers::Doing => format!("{prefix}doing.*.*"),
                }
            }
        };
        let mut cursor = cursor.unwrap_or(Cursor {
            after: 0,
            last: stream.cached_info().state.last_sequence,
        });
        let mut page = Page::default();
        for _ in 0..limit.get() {
            if cursor.after >= cursor.last {
                return Ok(page);
            }
            let raw = match stream
                .get_first_raw_message_by_subject(&filter, cursor.after + 1)
                .await
            {
                Ok(raw) if raw.sequence <= cursor.last => raw,
                Ok(_) => return Ok(page),
                Err(e) if e.kind() == RawMessageErrorKind::NoMessageFound => return Ok(page),
                Err(e) => return Err(e.into()),
            };
            ensure!(raw.sequence > cursor.after, "bucket cursor did not advance");
            cursor.after = raw.sequence;
            page.purged += match target {
                Target::History(_) => self.trim(&stream, &prefix, raw).await?,
                Target::Owner { until, .. } => self.trim_marker(&stream, raw, until).await?,
            };
        }
        page.next = (cursor.after < cursor.last).then_some(cursor);
        Ok(page)
    }

    async fn trim(&mut self, stream: &Stream, prefix: &str, raw: StreamMessage) -> Result<u64> {
        let Some(key) = raw.subject.strip_prefix(prefix) else {
            return Ok(0);
        };
        check_kv_key(key)?;
        let before = if self.unit == "coordinator" && evidence_part(key) && is_purge(&raw) {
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
        self.purge(stream, &raw, before).await
    }

    /// The subject of `raw` matched the filter of its [`OwnerMarkers`].
    async fn trim_marker(
        &mut self,
        stream: &Stream,
        raw: StreamMessage,
        until: i128,
    ) -> Result<u64> {
        if !is_purge(&raw) || raw.time.unix_timestamp_nanos() > until {
            return Ok(0);
        }
        let last = match stream.get_last_raw_message_by_subject(&raw.subject).await {
            Ok(last) => last.sequence,
            Err(e) if e.kind() == RawMessageErrorKind::NoMessageFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        if last != raw.sequence {
            return Ok(0);
        }
        let Some(before) = raw.sequence.checked_add(1) else {
            return Ok(0);
        };
        self.purge(stream, &raw, before).await
    }

    /// Purge the exact subject of `raw` below `before`, which spares any record
    /// written since `raw` was read.
    async fn purge(&mut self, stream: &Stream, raw: &StreamMessage, before: u64) -> Result<u64> {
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

fn is_purge(raw: &StreamMessage) -> bool {
    raw.headers
        .get("KV-Operation")
        .is_some_and(|op| op.as_str() == "PURGE")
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
    use crate::{
        Hub, ScriptedClock,
        hub::{Delivery, Draft, Revision, nats::NatsHub},
    };
    use futures::StreamExt;
    use serde_json::json;
    use std::sync::Arc;

    async fn start() -> LaidOut {
        start_for(UNIT).await
    }

    async fn start_for(unit: &str) -> LaidOut {
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        LaidOut::start(&layout, &[unit]).await
    }

    const UNIT: &str = "coordinator";
    const STREAM: &str = "KV_doc_coordinator";
    const PREFIX: &str = "$KV.doc_coordinator.";

    async fn pending_past(server: &LaidOut) -> (NatsHub, Delivery, String, Revision) {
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
        (hub, delivery, name, past)
    }

    #[tokio::test]
    async fn appends_cannot_keep_a_pass_from_revisiting_a_settled_past() {
        let server = start().await;
        let admin = server.admin();
        let (hub, delivery, name, past) = pending_past(&server).await;
        let store = admin.get_key_value(bucket(UNIT)).await.unwrap();
        store.put("stuck.backlog", "0".into()).await.unwrap();
        let mut cursor = None;
        // Read Stuck, Trying and the still pending Past, adding a matching
        // record between every pair of pages.
        for i in 1..=3 {
            let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
            let page = lock
                .reclaim(History::Stuck, cursor, NonZeroUsize::MIN)
                .await
                .unwrap();
            assert_eq!(page.purged, 0);
            assert!(page.next.is_some());
            cursor = page.next;
            store
                .put(format!("stuck.more{i}"), "0".into())
                .await
                .unwrap();
        }
        delivery.ack().await.unwrap();
        let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let end = lock
            .reclaim(History::Stuck, cursor, NonZeroUsize::MIN)
            .await
            .unwrap();
        assert_eq!((end.next, end.purged), (None, 0));
        let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        let revisit = lock
            .reclaim(History::Stuck, end.next, 3.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(revisit.purged, 2);
        assert_eq!(hub.doc_get(&name).await.unwrap().unwrap().revision, past);
        assert_eq!(store.stream.get_info().await.unwrap().state.messages, 5);
    }

    #[tokio::test]
    async fn past_needs_settlement_and_keeps_a_later_write() {
        let server = start().await;
        let admin = server.admin();
        let (hub, delivery, name, past) = pending_past(&server).await;
        let stream = admin.get_stream(STREAM).await.unwrap();
        let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
        assert_eq!(
            lock.reclaim(History::Stuck, None, 3.try_into().unwrap())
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
            .reclaim(History::Evidence, None, 2.try_into().unwrap())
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
        assert!(page.next.is_some());
        let end = lock
            .reclaim(History::Evidence, page.next, 10.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!((end.next, end.purged), (None, 0));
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

    const OWNER: &str = "owner";
    const OWNER_STREAM: &str = "KV_doc_owner";
    const AGE: Duration = Duration::from_secs(3600);

    /// The time of the hub's record `sequence`, and `after` more.
    async fn clock_at(stream: &Stream, sequence: u64, after: Duration) -> ScriptedClock {
        let raw = stream.get_raw_message(sequence).await.unwrap();
        let time =
            chrono::DateTime::from_timestamp(raw.time.unix_timestamp(), raw.time.nanosecond());
        ScriptedClock::new(time.unwrap() + after)
    }

    /// Past the age of whatever a test writes after `clock` was read.
    fn later(clock: &ScriptedClock) -> ScriptedClock {
        ScriptedClock::new(clock.now() + AGE)
    }

    async fn owner_page(
        admin: &Context,
        markers: OwnerMarkers,
        clock: &ScriptedClock,
        cursor: Option<Cursor>,
        limit: usize,
    ) -> Page {
        let lock = BucketMaintenance::acquire(admin, OWNER).await.unwrap();
        let limit = limit.try_into().unwrap();
        lock.reclaim_owner(markers, AGE, clock, cursor, limit)
            .await
            .unwrap()
    }

    async fn messages(stream: &Stream) -> u64 {
        stream.get_info().await.unwrap().state.messages
    }

    #[tokio::test]
    async fn owner_markers_go_page_by_page_and_all_else_stays() {
        let server = start_for(OWNER).await;
        let admin = server.admin();
        let hub = server
            .connect(OWNER, Arc::new(ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let store = admin.get_key_value(bucket(OWNER)).await.unwrap();
        let stream = admin.get_stream(OWNER_STREAM).await.unwrap();
        // As the owner leaves them: each deletion keeps its marker alone.
        for key in ["pending.r-1", "pending.r-2", "doing.q-1.p-1"] {
            let name = format!("doc.owner.{key}");
            let made = hub.doc_create(&name, json!({})).await.unwrap();
            hub.doc_delete(&name, made).await.unwrap();
        }
        let live = hub
            .doc_create("doc.owner.pending.r-3", json!("live"))
            .await
            .unwrap();
        store.delete("pending.r-4").await.unwrap();
        // Of another shape or family.
        for other in ["pending.r.x", "doing.q-1", "doing.q.p.x", "note.n-1"] {
            store.purge(other).await.unwrap();
        }
        // A marker with a later value is not its key's last record.
        store.purge("pending.r-5").await.unwrap();
        let rewritten = store.put("pending.r-5", "1".into()).await.unwrap();
        assert_eq!(messages(&stream).await, 11);
        let clock = clock_at(&stream, rewritten, AGE).await;

        let first = owner_page(admin, OwnerMarkers::Pending, &clock, None, 1).await;
        assert_eq!(first.purged, 1);
        assert!(first.next.is_some());
        // Written in the pass and old enough, but above its ceiling.
        store.purge("pending.r-6").await.unwrap();
        let clock = later(&clock);
        let second = owner_page(admin, OwnerMarkers::Pending, &clock, first.next, 1).await;
        assert_eq!(second.purged, 1);
        assert!(second.next.is_some());
        let end = owner_page(admin, OwnerMarkers::Pending, &clock, second.next, 10).await;
        assert_eq!((end.next, end.purged), (None, 0));
        assert_eq!(messages(&stream).await, 10);
        let again = owner_page(admin, OwnerMarkers::Pending, &clock, None, 10).await;
        assert_eq!((again.next, again.purged), (None, 1));
        let doing = owner_page(admin, OwnerMarkers::Doing, &clock, None, 10).await;
        assert_eq!((doing.next, doing.purged), (None, 1));

        // The live value, the tombstone, four other keys, and the marker with its value.
        assert_eq!(messages(&stream).await, 8);
        for gone in ["pending.r-1", "pending.r-2", "pending.r-6", "doing.q-1.p-1"] {
            assert!(store.entry(gone).await.unwrap().is_none(), "{gone}");
        }
        for kept in [
            "pending.r-4",
            "pending.r.x",
            "doing.q-1",
            "doing.q.p.x",
            "note.n-1",
        ] {
            assert!(store.entry(kept).await.unwrap().is_some(), "{kept}");
        }
        let doc = hub.doc_get("doc.owner.pending.r-3").await.unwrap().unwrap();
        assert_eq!(doc.revision, live);
        let last = store.entry("pending.r-5").await.unwrap().unwrap();
        assert_eq!(last.revision, rewritten);
        assert!(stream.get_raw_message(rewritten - 1).await.is_ok());
    }

    #[tokio::test]
    async fn an_owner_marker_goes_at_its_age_and_not_before() {
        let server = start_for(OWNER).await;
        let admin = server.admin();
        let store = admin.get_key_value(bucket(OWNER)).await.unwrap();
        let stream = admin.get_stream(OWNER_STREAM).await.unwrap();
        store.purge("pending.r-1").await.unwrap();
        let clock = clock_at(&stream, 1, AGE).await;
        let young = ScriptedClock::new(clock.now() - Duration::from_nanos(1));
        let page = owner_page(admin, OwnerMarkers::Pending, &young, None, 10).await;
        assert_eq!((page.next, page.purged), (None, 0));
        assert_eq!(messages(&stream).await, 1);
        let page = owner_page(admin, OwnerMarkers::Pending, &clock, None, 10).await;
        assert_eq!((page.next, page.purged), (None, 1));
        assert_eq!(messages(&stream).await, 0);
    }

    #[tokio::test]
    async fn a_rewrite_at_any_point_of_an_owner_purge_stays() {
        let server = start_for(OWNER).await;
        let admin = server.admin();
        let store = admin.get_key_value(bucket(OWNER)).await.unwrap();
        let stream = admin.get_stream(OWNER_STREAM).await.unwrap();
        store.purge("pending.r-1").await.unwrap();
        let raw = stream.get_raw_message(1).await.unwrap();
        let until = raw.time.unix_timestamp_nanos();
        let mut lock = BucketMaintenance::acquire(admin, OWNER).await.unwrap();
        // After the marker was read, and before its key's last record is.
        let new = store.put("pending.r-1", "new".into()).await.unwrap();
        let observed = raw.clone();
        assert_eq!(lock.trim_marker(&stream, raw, until).await.unwrap(), 0);
        assert_eq!(messages(&stream).await, 2);
        // After that too: the purge itself stops at the marker.
        let before = observed.sequence + 1;
        assert_eq!(lock.purge(&stream, &observed, before).await.unwrap(), 1);
        lock.finish().await.unwrap();
        assert_eq!(messages(&stream).await, 1);
        let last = store.entry("pending.r-1").await.unwrap().unwrap();
        assert_eq!((last.revision, last.value), (new, "new".into()));
    }

    #[tokio::test]
    async fn owner_markers_need_the_lock_the_owner_and_the_same_bucket() {
        let server = start_for(OWNER).await;
        let admin = server.admin();
        let store = admin.get_key_value(bucket(OWNER)).await.unwrap();
        let stream = admin.get_stream(OWNER_STREAM).await.unwrap();
        store.purge("pending.r-1").await.unwrap();
        let clock = clock_at(&stream, 1, AGE).await;
        // Another unit's bucket is refused, and its lock is released.
        for _ in 0..2 {
            let lock = BucketMaintenance::acquire(admin, UNIT).await.unwrap();
            let page = lock
                .reclaim_owner(OwnerMarkers::Pending, AGE, &clock, None, NonZeroUsize::MIN)
                .await;
            assert!(page.is_err());
        }
        // A replacement holds the same lock.
        let mut lock = BucketMaintenance::acquire(admin, OWNER).await.unwrap();
        assert!(BucketMaintenance::acquire(admin, OWNER).await.is_err());
        // One that ignores it reuses the sequence, and is found before the purge.
        let raw = stream.get_raw_message(1).await.unwrap();
        admin.delete_stream(OWNER_STREAM).await.unwrap();
        let replacement = admin
            .create_stream(stream.cached_info().config.clone())
            .await
            .unwrap();
        store.purge("pending.r-1").await.unwrap();
        let until = raw.time.unix_timestamp_nanos();
        let refused = lock.trim_marker(&stream, raw, until).await.unwrap_err();
        assert!(refused.to_string().contains("bucket replaced"), "{refused}");
        assert_eq!(messages(&replacement).await, 1);
        lock.finish().await.unwrap();
        let page = owner_page(admin, OwnerMarkers::Pending, &later(&clock), None, 10).await;
        assert_eq!(page.purged, 1);
    }
}
