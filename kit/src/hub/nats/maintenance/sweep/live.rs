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

    /// Whether a replacement gets the lock, which it then gives back.
    async fn replaceable(&self) -> bool {
        match BucketMaintenance::acquire(self.admin(), UNIT).await {
            Ok(lock) => lock.finish().await.is_ok(),
            Err(_) => false,
        }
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
    assert!(!hold.unanswered);
    hold.release().await.unwrap();

    // The place in the old bucket, past the end of the new one or not, is no place in it.
    for _ in 0..20 {
        site.delete("new").await;
    }
    site.at(STREAM, DAY).await;
    let swept = site.sweep(100, Some(found.swept.next)).await.unwrap();
    assert_eq!((read(&swept), swept.keys), (2, 1));
}

fn busy(swept: Result<Swept>) -> Busy {
    swept.unwrap_err().downcast().unwrap()
}

#[tokio::test]
async fn a_sweep_s_lock_is_taken_over_at_its_time_and_no_other_holder_s() {
    let site = Site::start().await;
    site.delete("old").await;

    // Another holder's stays, however old.
    let other = BucketMaintenance::acquire(site.admin(), UNIT)
        .await
        .unwrap();
    site.at(STREAM, 365 * DAY).await;
    let held = busy(site.sweep(100, None).await);
    assert_eq!((held.lock.as_str(), held.holder), (LOCK, Holder::Other));
    other.finish().await.unwrap();

    // A sweep that ended before it purged.
    let mut ended = site.hold().await.unwrap();
    site.at(LOCK, RECOVER - Duration::from_nanos(1)).await;
    assert_eq!(busy(site.sweep(100, None).await).holder, Holder::Sweep);
    assert!(!site.replaceable().await);
    site.at(LOCK, RECOVER).await;
    // Of two that find it, one has it.
    let (a, b) = tokio::join!(site.hold(), site.hold());
    let (next, late) = match (a, b) {
        (Ok(next), Err(late)) | (Err(late), Ok(next)) => (next, late),
        (a, b) => panic!("{} {}", a.is_ok(), b.is_ok()),
    };
    assert!(late.to_string().contains(LOCK), "{late:#}");
    // The first one, still there, neither purges nor gives back what is not its own.
    assert!(purge(&mut ended, &site.stream, &[]).await.is_err());
    assert!(!ended.unanswered);
    assert!(ended.release().await.is_err());
    assert!(!site.replaceable().await);
    assert!(!next.release().await.unwrap());
    assert!(site.replaceable().await);

    // The next one goes on by itself once it is time.
    drop(site.hold().await.unwrap());
    site.at(LOCK, DAY).await;
    let swept = site.sweep(100, None).await.unwrap();
    assert_eq!((swept.keys, swept.lock_kept), (1, false));
    assert!(!site.locked().await);
}

/// A holder stops between its last look at the bucket and the purge, for longer than any
/// sweep waits. Sweeps go on, and no replacement comes before the purge does.
#[tokio::test]
async fn a_purge_that_comes_after_a_takeover_meets_no_new_bucket() {
    let site = Site::start().await;
    site.delete("late").await;
    let marker = site.state().await.last_sequence;
    let mut stopped = site.hold().await.unwrap();
    purge(&mut stopped, &site.stream, &[]).await.unwrap();

    // One that would wait for less waits as long as this one was to.
    site.at(LOCK, RECOVER - Duration::from_nanos(1)).await;
    let short = Hold::take(site.admin(), UNIT, LEAST_RECOVERY, &site.clock).await;
    let early = short.map(drop).unwrap_err();
    assert_eq!(early.downcast::<Busy>().unwrap().holder, Holder::Sweep);

    // Also a page with nothing to purge does not release it, nor does the one after that,
    // which need not wait.
    site.at(LOCK, RECOVER).await;
    for _ in 0..2 {
        let swept = site.sweep(100, None).await.unwrap();
        assert_eq!((swept.keys, swept.lock_kept), (0, true));
        assert!(!site.replaceable().await);
    }
    site.put("young").await;
    let late = site.stream.purge().sequence(marker + 1);
    let late = late.filter(format!("{STEM}late")).await.unwrap();
    assert_eq!(late.purged, 1);
    assert_eq!(site.state().await.messages, 1);
    // It lost the lock, and says so before anything else.
    assert!(stopped.release().await.is_err());
    assert!(!site.replaceable().await);
}

/// A holder stops between its last claim and the deletion of the lock. Sweeps go on after
/// its time, whether it ever sends that or not, and no replacement comes either way.
#[tokio::test]
async fn a_release_that_never_comes_or_comes_late_lets_sweeps_go_on() {
    let site = Site::start().await;
    site.delete("old").await;
    let mut stopped = site.hold().await.unwrap();
    stopped.say(Phase::Releasing).await.unwrap();
    site.at(LOCK, RECOVER - Duration::from_nanos(1)).await;
    assert_eq!(busy(site.sweep(100, None).await).holder, Holder::Releasing);
    assert!(!site.replaceable().await);

    site.at(LOCK, DAY).await;
    let swept = site.sweep(100, None).await.unwrap();
    assert_eq!((swept.keys, swept.lock_kept), (1, true));
    assert!(!site.replaceable().await);

    // It comes as another sweep is at work, whose purges are on their way.
    let mut at_work = site.hold().await.unwrap();
    purge(&mut at_work, &site.stream, &[]).await.unwrap();
    stopped.delete().await.unwrap();
    assert!(!site.locked().await);
    assert!(!site.replaceable().await);
    assert!(!site.locked().await);
    assert!(at_work.release().await.is_err());
    // The next ones have a lock of their own, and do not release it either.
    for _ in 0..2 {
        let swept = site.sweep(100, None).await.unwrap();
        assert!(swept.lock_kept && site.locked().await);
        assert!(!site.replaceable().await);
    }

    // By hand, once nothing is on its way.
    for stream in [LOCK.to_owned(), guard(LOCK)] {
        assert!(!site.replaceable().await);
        site.admin().delete_stream(stream).await.unwrap();
    }
    assert!(site.replaceable().await);
    let swept = site.sweep(100, None).await.unwrap();
    assert!(!swept.lock_kept && !site.locked().await);
}

/// The deletion comes between the guard and the claim on the lock that it takes away.
#[tokio::test]
async fn a_release_during_its_takeover_leaves_replacement_out() {
    let site = Site::start().await;
    for _ in 0..30 {
        let mut stopped = site.hold().await.unwrap();
        stopped.say(Phase::Releasing).await.unwrap();
        site.at(LOCK, RECOVER).await;
        let (next, gone, replaced) = tokio::join!(
            site.hold(),
            stopped.delete(),
            BucketMaintenance::acquire(site.admin(), UNIT)
        );
        gone.unwrap();
        // Never both: the sweep may purge only where no replacement got in.
        assert!(next.is_err() || replaced.is_err());
        for stream in [LOCK.to_owned(), guard(LOCK)] {
            let _ = site.admin().delete_stream(stream).await;
        }
    }
}

#[tokio::test]
async fn a_stale_claim_is_none_on_a_lock_made_since() {
    let site = Site::start().await;
    let mut stale = site.hold().await.unwrap();
    site.admin().delete_stream(LOCK).await.unwrap();
    // Its claim has the same sequence.
    let now = site.hold().await.unwrap();
    assert_eq!(now.claim, stale.claim);
    assert!(stale.say(Phase::Held).await.is_err());
    now.release().await.unwrap();
}

/// What a watch was not read for is swept, and it says so in place of silence.
#[tokio::test]
async fn a_watch_left_unread_ends_before_a_sweep_can_take_what_it_missed() {
    let site = Site::start().await;
    let made = site.put("seen").await;
    for (unread, ends) in [(UNREAD / 2, false), (UNREAD * 2, true)] {
        let config = pull::Config {
            deliver_policy: DeliverPolicy::LastPerSubject,
            filter_subject: format!("{STEM}seen"),
            ..Default::default()
        };
        // The same where the making of the watch itself was held up.
        let mut began = crate::hub::nats::Moment::now();
        began.wall -= unread;
        let one = site.hub.watch_since("doc.state.seen", began).await;
        let all = site.hub.watch_all_since("doc.state.", began).await;
        assert_eq!((one.is_err(), all.is_err()), (ends, ends), "{unread:?}");
        let mut reader = site.hub.reader(STREAM, config).await.unwrap();
        let line = crate::hub::nats::connects(&reader.conn);
        let created = site.stream.cached_info().created;
        reader.watched = Some(("doc.state.seen".into(), created, line));
        reader.caught_up.lock().unwrap().wall -= unread;
        let mut watch = crate::hub::nats::revisions(reader, UNIT, "doc_state");
        let first = watch.next().await.unwrap();
        assert_eq!(first.is_err(), ends, "{unread:?}");
        match first {
            Ok(doc) => assert_eq!(doc.revision, made),
            Err(e) => {
                assert!(e.to_string().contains("doc.state.seen"), "{e}");
                assert!(watch.next().await.is_none());
            }
        }
    }
    let sweep = Sweep {
        min_age: UNREAD * 2 - Duration::from_nanos(1),
        recover_after: RECOVER,
        records: NonZeroUsize::MIN,
    };
    let refused = BucketMaintenance::sweep(site.admin(), UNIT, sweep, None, &site.clock).await;
    assert!(refused.is_err());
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
