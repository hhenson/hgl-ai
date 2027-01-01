//! The sweep on a live JetStream.
use std::sync::Arc;

use serde_json::json;

use super::super::tests::replace;
use super::*;
use crate::{
    Hub, ScriptedClock,
    hub::nats::NatsHub,
    testing::layout::{LaidOut, Layout},
};

const UNIT: &str = "state";
const STREAM: &str = "KV_doc_state";
const LOCK: &str = "MAINT_doc_state";
const STEM: &str = "$KV.doc_state.";
const DAY: Duration = Duration::from_secs(86_400);
const RECOVER: Duration = Duration::from_secs(600);

struct Site {
    server: LaidOut,
    hub: NatsHub,
    stream: Stream,
    /// A day past the last record when it was set: all written until then is old enough.
    clock: ScriptedClock,
}

impl Site {
    async fn start() -> Self {
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &[UNIT]).await;
        let clock = ScriptedClock::at_epoch();
        let hub = server.connect(UNIT, Arc::new(clock.clone())).await.unwrap();
        let stream = server.admin().get_stream(STREAM).await.unwrap();
        Self {
            server,
            hub,
            stream,
            clock,
        }
    }

    fn admin(&self) -> &Context {
        self.server.admin()
    }

    async fn put(&self, key: &str) -> crate::hub::Revision {
        let name = format!("doc.state.{key}");
        self.hub.doc_create(&name, json!(key)).await.unwrap()
    }

    async fn delete(&self, key: &str) {
        let made = self.put(key).await;
        let name = format!("doc.state.{key}");
        self.hub.doc_delete(&name, made).await.unwrap();
    }

    async fn state(&self) -> async_nats::jetstream::stream::State {
        self.stream.get_info().await.unwrap().state
    }

    /// The clock at `after` past the last record of `stream`.
    async fn at(&self, stream: &str, after: Duration) {
        let stream = self.admin().get_stream(stream).await.unwrap();
        let last = stream.cached_info().state.last_timestamp;
        self.clock.set(hub_time(last).unwrap() + after);
    }

    async fn sweep(&self, records: usize, from: Option<Resume>) -> Result<Swept> {
        let sweep = Sweep {
            min_age: DAY,
            recover_after: RECOVER,
            records: records.try_into().unwrap(),
        };
        BucketMaintenance::sweep(self.admin(), UNIT, sweep, from, &self.clock).await
    }

    async fn hold(&self) -> Result<Hold<'_>> {
        Hold::take(self.admin(), UNIT, RECOVER, &self.clock).await
    }

    async fn locked(&self) -> bool {
        self.admin().get_stream(LOCK).await.is_ok()
    }
}

fn read(swept: &Swept) -> u64 {
    swept.families.values().map(|f| f.records).sum()
}

#[tokio::test]
async fn a_thousand_deleted_keys_leave_the_ten_live_ones() {
    let site = Site::start().await;
    for i in 0..1000 {
        site.delete(&format!("picture.k{i}")).await;
    }
    for i in 0..10 {
        site.put(&format!("live.k{i}")).await;
    }
    let before = site.state().await;
    assert_eq!((before.subjects_count, before.messages), (1010, 1010));
    site.at(STREAM, DAY).await;

    let (mut from, mut calls, mut keys) = (None, 0, 0);
    let mut families = BTreeMap::<String, Family>::new();
    loop {
        let swept = site.sweep(300, from).await.unwrap();
        assert!(read(&swept) <= 300);
        (calls, keys) = (calls + 1, keys + swept.keys);
        assert_eq!(swept.purged, swept.keys);
        for (family, of) in swept.families {
            let all = families.entry(family).or_default();
            all.records += of.records;
            all.bytes += of.bytes;
        }
        from = Some(swept.next);
        if swept.end {
            break;
        }
    }
    let after = site.state().await;
    assert_eq!((after.subjects_count, after.messages), (10, 10));
    assert_eq!((calls, keys), (4, 1000));
    let subjects = |family: &str, n: u64| -> u64 {
        let len = |i| format!("{STEM}{family}.k{i}").len() as u64;
        (0..n).map(len).sum()
    };
    let live = Family {
        records: 10,
        // The value is the key as JSON.
        bytes: subjects("live", 10) + 10 * "\"live.k0\"".len() as u64,
    };
    let picture = Family {
        records: 1000,
        bytes: subjects("picture", 1000),
    };
    let want = [("live".into(), live), ("picture".into(), picture)];
    assert_eq!(families, want.into());
    assert!(!site.locked().await);
}

#[tokio::test]
async fn what_was_written_after_a_marker_stays_and_a_swept_key_is_new() {
    let site = Site::start().await;
    let doc = |key: &str| format!("doc.state.{key}");
    site.delete("again").await;
    let again = site.put("again").await;
    site.delete("gone").await;
    // A DEL keeps the values before it, which go with it.
    let store = site.admin().get_key_value("doc_state").await.unwrap();
    for value in ["1", "2"] {
        store.put("raw", value.into()).await.unwrap();
    }
    store.delete("raw").await.unwrap();
    assert_eq!(site.state().await.messages, 6);
    site.at(STREAM, DAY).await;
    let swept = site.sweep(100, None).await.unwrap();
    assert_eq!((swept.end, swept.keys, swept.purged), (true, 3, 5));
    assert_eq!(site.state().await.messages, 1);

    let kept = site.hub.doc_get(&doc("again")).await.unwrap().unwrap();
    assert_eq!((kept.revision, kept.value), (again, json!("again")));
    let update = site.hub.doc_update(&doc("again"), json!(2), again).await;
    update.unwrap();
    for key in ["gone", "raw"] {
        assert!(site.hub.doc_get(&doc(key)).await.unwrap().is_none());
        site.put(key).await;
    }
}

#[tokio::test]
async fn a_young_record_ends_a_call_and_the_next_reads_only_from_there() {
    let site = Site::start().await;
    site.put("live.a").await;
    site.delete("old").await;
    site.at(STREAM, DAY).await;
    site.delete("young").await;
    let first = site.sweep(100, None).await.unwrap();
    assert_eq!((first.end, read(&first), first.keys), (true, 2, 1));
    assert_eq!(site.state().await.subjects_count, 2);
    // Nothing is old enough yet.
    let none = site.sweep(100, Some(first.next)).await.unwrap();
    assert_eq!((none.end, read(&none), none.next), (true, 0, first.next));

    site.at(STREAM, DAY).await;
    let second = site.sweep(100, Some(first.next)).await.unwrap();
    assert_eq!((second.end, read(&second), second.keys), (true, 1, 1));
    assert_eq!(site.state().await.subjects_count, 1);
    // At the end of the bucket too the place is good for the next call.
    let end = site.sweep(100, Some(second.next)).await.unwrap();
    assert_eq!((end.end, read(&end), end.next), (true, 0, second.next));
    site.delete("later").await;
    site.at(STREAM, DAY).await;
    let third = site.sweep(100, Some(end.next)).await.unwrap();
    assert_eq!((read(&third), third.keys), (1, 1));
}

#[tokio::test]
async fn a_bucket_replaced_between_two_batches_is_not_purged() {
    let site = Site::start().await;
    for i in 0..=AT_ONCE {
        site.delete(&format!("k{i}")).await;
    }
    site.at(STREAM, DAY).await;
    let mut hold = site.hold().await.unwrap();
    let until = nanos(site.clock.now()) - span(DAY);
    let stream = site.admin().get_stream(STREAM).await.unwrap();
    let found = find(&stream, STEM, None, until, 100).await.unwrap();
    let marked: Vec<_> = found.marked.into_iter().collect();
    let (first, second) = marked.split_at(AT_ONCE);
    assert_eq!(purge(&mut hold, &stream, first).await.unwrap(), 8);

    let replacement = replace(site.admin(), &stream).await;
    // The same key again, at a sequence that the purge would reach.
    site.put(second[0].0.strip_prefix(STEM).unwrap()).await;
    let refused = purge(&mut hold, &stream, second).await.unwrap_err();
    assert_eq!(refused.to_string(), "bucket replaced");
    assert_eq!(replacement.get_info().await.unwrap().state.messages, 1);
    assert!(!hold.purging);
    hold.release().await.unwrap();

    // The place in the old bucket, past the end of the new one or not, is no place in it.
    for _ in 0..20 {
        site.delete("new").await;
    }
    site.at(STREAM, DAY).await;
    let swept = site.sweep(100, Some(found.swept.next)).await.unwrap();
    assert_eq!((read(&swept), swept.keys), (2, 1));
}

#[tokio::test]
async fn a_sweep_s_lock_is_taken_over_at_its_time_and_no_other_holder_s() {
    let site = Site::start().await;
    site.delete("old").await;
    let busy = |swept: Result<Swept>| swept.unwrap_err().downcast::<Busy>().unwrap();

    // Another holder's stays, however old.
    let other = BucketMaintenance::acquire(site.admin(), UNIT)
        .await
        .unwrap();
    site.at(STREAM, 365 * DAY).await;
    let held = busy(site.sweep(100, None).await);
    assert_eq!((held.lock.as_str(), held.sweep), (LOCK, false));
    other.finish().await.unwrap();

    // A sweep that ended with a purge on its way.
    let mut ended = site.hold().await.unwrap();
    ended.purging = true;
    site.at(LOCK, RECOVER - Duration::from_nanos(1)).await;
    assert!(busy(site.sweep(100, None).await).sweep);
    let replacement = BucketMaintenance::acquire(site.admin(), UNIT).await;
    assert!(replacement.is_err());
    site.at(LOCK, RECOVER).await;
    // Of two that find it, one has it.
    let (a, b) = tokio::join!(site.hold(), site.hold());
    let (next, late) = match (a, b) {
        (Ok(next), Err(late)) | (Err(late), Ok(next)) => (next, late),
        (a, b) => panic!("{} {}", a.is_ok(), b.is_ok()),
    };
    assert!(late.to_string().contains(LOCK), "{late:#}");
    // The first one, still there, neither goes on nor gives back what is not its own.
    assert!(purge(&mut ended, &site.stream, &[]).await.is_err());
    assert!(ended.release().await.is_err());
    assert!(site.locked().await);
    let replacement = BucketMaintenance::acquire(site.admin(), UNIT).await;
    assert!(replacement.is_err());
    next.release().await.unwrap();
    assert!(!site.locked().await);

    // The next one goes on by itself once it is time.
    drop(site.hold().await.unwrap());
    site.at(LOCK, DAY).await;
    let swept = site.sweep(100, None).await.unwrap();
    assert_eq!(swept.keys, 1);
    assert!(!site.locked().await);
}

#[tokio::test]
async fn a_stale_claim_is_none_on_a_lock_made_since() {
    let site = Site::start().await;
    site.delete("old").await;
    site.at(STREAM, DAY).await;
    let mut stale = site.hold().await.unwrap();
    site.admin().delete_stream(LOCK).await.unwrap();
    // Its claim has the same sequence.
    let now = site.hold().await.unwrap();
    assert_eq!(now.claim, stale.claim);
    assert!(stale.renew().await.is_err());
    now.release().await.unwrap();
}

/// The marker that a create found can be gone before the create writes over it.
#[tokio::test]
async fn a_create_while_its_marker_goes_is_no_conflict() {
    let site = Site::start().await;
    for i in 0..300 {
        let key = format!("k{i}");
        site.delete(&key).await;
        let marker = site.state().await.last_sequence;
        let purge = site.stream.purge().sequence(marker + 1);
        let purge = purge.filter(format!("{STEM}{key}")).into_future();
        let name = format!("doc.state.{key}");
        let (made, purged) = tokio::join!(site.hub.doc_create(&name, json!(i)), purge);
        purged.unwrap();
        let doc = site.hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(doc.revision, made.unwrap());
    }
}
