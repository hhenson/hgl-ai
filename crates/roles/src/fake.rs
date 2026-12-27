//! An in-memory bus for the loop tests: per-seat queues, redelivery after `nak`, leases,
//! and a record of every ack, nak and in-progress.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use hgl_ai_bus::Registry;
use hgl_ai_bus::{BusError, Result};
use hgl_ai_proto::{
    HostRecord, Kind, Note, ProviderTurnUsage, QuotaRefusal, Seat, TaskKey, TreeRecord,
    UsageRecord, ended_key,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::time::DelayQueue;

use hgl_ai_bridge::bus::{
    BuildDelivery, BusApi, CheckoutBus, CompletionBus, DeliveryApi, EventBus, HistoryBus, HostBus,
    InboxApi, InboxBus, LeaseApi, LeaseBus, NoteBus, PromptBus, StateRead, TaskBus,
};
use hgl_ai_bridge::disk::DiskProbe;

/// JetStream's `max_deliver` of an inbox (docs/protocol.md §3): unlimited.
const MAX_DELIVER: u64 = u64::MAX;

/// Take one from a counter, `false` when it is already zero.
///
/// A compare-exchange loop rather than `fetch_update`: the latter is deprecated under
/// Rust 1.100, while `try_update` is not available on every toolchain the fleet builds
/// with.
fn take_one(counter: &AtomicU64) -> bool {
    let mut n = counter.load(Ordering::SeqCst);
    loop {
        if n == 0 {
            return false;
        }
        match counter.compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(current) => n = current,
        }
    }
}

/// A watchdog record the bridge wrote, and every sequence acked by then.
pub type HeldRecord = (hgl_ai_bus::InboxHeld, BTreeSet<u64>);

#[derive(Debug, Clone, PartialEq)]
pub enum Ev {
    Ack,
    Nak(Duration),
    Term,
    Progress,
}

/// Ordered independently of clock resolution, including events on one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownEvent {
    TurnExited,
    Nak(u64),
    Finished,
}

/// (seq, delivery count, subject, msg_id, note, stream creation time)
type Queued = (u64, u64, String, Option<String>, Note, i128);

/// One server timeline per fake bus, driven by the test's paused Tokio clock.
/// A cancelled pull drops its receiver. A NAK outlives the pull and the inbox.
enum Scheduled {
    Reply(oneshot::Sender<()>),
    Redeliver(Seat, Box<Queued>),
}

type Schedule = mpsc::UnboundedSender<(Instant, Scheduled)>;

/// Per-slot signed KV payload and CAS revision.
type NoticeSlotState = (Option<hgl_ai_bus::PendingNotice>, u64);

/// Simulated `HGL_BUILD` KV revisions per key: `key -> Vec<(revision, bytes)>`.
type BuildEntries = HashMap<String, Vec<(u64, Vec<u8>)>>;

struct StateWatch(tokio::sync::watch::Sender<u64>);

impl Default for StateWatch {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(0).0)
    }
}

impl StateWatch {
    fn bump(&self) {
        self.0.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.subscribe()
    }
}

/// Hold a hub operation after signalling its caller. Closing the gate's
/// semaphore lets this and all subsequent calls through.
pub struct Pause {
    entered: Notify,
    gate: tokio::sync::Semaphore,
}

impl Pause {
    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    pub fn resume(&self) {
        self.gate.close();
    }

    async fn wait(&self) {
        self.entered.notify_one();
        let _ = self.gate.acquire().await;
    }
}

#[derive(Default)]
struct Inner {
    host_lookup: Mutex<Option<(Arc<Pause>, bool)>>,
    progress: Mutex<Option<Arc<Pause>>>,
    refresh_pauses: Mutex<HashMap<String, Arc<Pause>>>,
    fail_age: AtomicBool,
    age_reads: AtomicU64,
    held_takes: AtomicU64,
    queues: Mutex<HashMap<Seat, VecDeque<Queued>>>,
    notify: Notify,
    schedule: std::sync::OnceLock<Schedule>,
    resumed: Notify,
    changed: Notify,
    admitted: Mutex<BTreeSet<u64>>,
    answered: Mutex<BTreeSet<String>>,
    settled_notify: Notify,
    sent: Mutex<Vec<Note>>,
    sent_ids: Mutex<std::collections::HashSet<String>>,
    /// Every `send_with_id` attempt (message id, note) in call order, including retries.
    sent_id_calls: Mutex<Vec<(String, Note)>>,
    /// Committed notes retained in the simulated `HGL_NOTES` stream.
    /// Survives `expire_dup_window` so `retained_note` reconciles prior publication.
    retained_notes: Mutex<Vec<hgl_ai_bus::StreamNote>>,
    discard_reads_down: AtomicBool,
    /// Simulated `HGL_BUILD` KV revisions per key: `key -> Vec<(revision, bytes)>`.
    build_entries: Mutex<BuildEntries>,
    /// Simulated `HGL_STATE/moved.build.<id>` entries.
    build_moves: Mutex<HashMap<String, hgl_ai_proto::build::BuildMove>>,
    /// Configured coordinator seat for build-recovery validation (defaults to `Github::default().coord_seat`).
    coord_seat: Mutex<Option<Seat>>,
    /// `send_with_id` calls that commit the note but lose their reply, by kind.
    send_lost_replies: Mutex<HashMap<Kind, u64>>,
    routes: Mutex<HashMap<u64, hgl_ai_proto::routing::RoutingEvent>>,
    decisions: Mutex<Vec<hgl_ai_proto::screen::ScreenLog>>,
    controller_turns: Mutex<Vec<(Kind, u64)>>,
    /// Each held set recorded per seat, with the sequences acked by then.
    held: Mutex<HashMap<Seat, Vec<HeldRecord>>>,
    held_now: Mutex<HashMap<Seat, hgl_ai_bus::InboxHeld>>,
    /// Durable release record and CAS revision per seat (hgl-ai#764).
    release_now: Mutex<HashMap<Seat, (hgl_ai_bus::InboxRelease, u64)>>,
    /// Every committed durable release record per seat, oldest first.
    release_history: Mutex<HashMap<Seat, Vec<hgl_ai_bus::InboxRelease>>>,
    /// Per-slot signed KV payloads and CAS revision: `(seat, slot) -> (live payload, rev)`.
    release_notices: Mutex<HashMap<(Seat, u64), NoticeSlotState>>,
    release_notice_puts: AtomicU64,
    release_notice_purge_failures: Mutex<usize>,
    /// Pause `inbox_release_notice_state` before reading the slot revision.
    notice_state_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    notice_states_held: AtomicU64,
    /// Pause `inbox_release_notice_put` before applying the slot CAS write.
    notice_put_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    notice_puts_held: AtomicU64,
    /// Pause `inbox_release_notice_purge` before applying the slot CAS purge.
    notice_purge_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    notice_purges_held: AtomicU64,
    release_refused: std::sync::atomic::AtomicBool,
    release_read_failures: Mutex<usize>,
    /// Stale `(record, rev)` snapshots returned by the next `inbox_release_get` calls
    /// (simulating JetStream KV direct-get lag behind the Raft leader).
    stale_release_reads: Mutex<VecDeque<(hgl_ai_bus::InboxRelease, u64)>>,
    /// Stale `(payload, rev)` snapshots returned by the next `inbox_release_notice_get`
    /// calls for `(seat, slot)` (simulating JetStream KV direct-get lag on a slot).
    stale_notice_reads: Mutex<HashMap<(Seat, u64), VecDeque<NoticeSlotState>>>,
    release_lost_replies: Mutex<usize>,
    /// Pause right after `inbox_release_get` reads the revision (before lease confirmation).
    release_get_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    release_gets_held: AtomicU64,
    /// Pause the next `inbox_release_update` (after lease confirmation).
    release_update_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    release_updates_held: AtomicU64,
    /// Simulated consumer ack_floor per seat, when explicitly set by a test.
    settled_through: Mutex<HashMap<Seat, u64>>,
    inbox_stream: Mutex<i128>,
    /// Fail the next `n` `inbox_settled_through` calls.
    settled_through_failures: Mutex<usize>,
    /// Held-record writes that would settle the given sequence, failed so many times.
    settle_failures: Mutex<Option<(u64, usize)>>,
    /// Held-record writes that would drop the given sequence from `owed`, failed so
    /// many times.
    removal_failures: Mutex<Option<(u64, usize)>>,
    held_refused: std::sync::atomic::AtomicBool,
    /// Held-record writes that commit but lose their reply.
    held_lost_replies: Mutex<usize>,
    held_read_failures: Mutex<usize>,
    /// Acks the hub takes but whose confirmation is lost, once each.
    lost_acks: Mutex<std::collections::HashSet<u64>>,
    /// Terms the hub takes but whose confirmation is lost, once each.
    lost_terms: Mutex<std::collections::HashSet<u64>>,
    /// Acks that fail without being accepted by the hub, `n` times per seq.
    ack_failures: Mutex<HashMap<u64, usize>>,
    /// Terms that fail without being accepted by the hub, `n` times per seq.
    term_failures: Mutex<HashMap<u64, usize>>,
    quota_refusals: Mutex<Vec<QuotaRefusal>>,
    provider_turns: Mutex<Vec<ProviderTurnUsage>>,
    turns: Mutex<Vec<hgl_ai_proto::turns::TurnRecord>>,
    usage: Mutex<Vec<UsageRecord>>,
    state: Mutex<HashMap<String, String>>,
    /// Hub events published through [`EventBus::publish_event`], with their sequence and
    /// publish time.
    events_published: Mutex<Vec<(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)>>,
    /// The event stream's next sequence.
    event_seq: AtomicU64,
    /// The next event publishes that fail before committing.
    event_publish_failures: AtomicU64,
    /// The next event publishes that commit and then lose their reply.
    event_publish_lost_replies: AtomicU64,
    /// The next event publishes that never answer, as when the hub stalls silently.
    event_publish_hangs: AtomicU64,
    /// The ids already published: the hub drops a republication by message id.
    published_ids: Mutex<std::collections::HashSet<String>>,
    precheck_rules: Mutex<Option<(String, u64)>>,
    hosts: Mutex<Vec<HostRecord>>,
    deleted_hosts: Mutex<Vec<String>>,
    trees: Mutex<BTreeMap<String, TreeRecord>>,
    tree_scans: AtomicU64,
    tree_read_down: AtomicBool,
    tree_put_down: AtomicBool,
    tree_del_down: AtomicBool,
    state_down: AtomicBool,
    /// Remaining `state_get` failures by key.
    state_get_failures: Mutex<HashMap<String, u64>>,
    /// While set, each `tree_merge` waits for a permit ([`FakeBus::hold_tree_merges`]).
    merge_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// `tree_merge` calls waiting at the gate.
    merges_held: AtomicU64,
    events: Mutex<Vec<(u64, Ev)>>,
    last_ack_attempt: Mutex<HashMap<u64, u64>>,
    seq: AtomicU64,
    /// name -> (holder, revision)
    leases: Mutex<HashMap<String, (String, u64)>>,
    /// All confirmed takes and refreshes on the runtime's clock.
    confirmed: Mutex<HashMap<String, Vec<Instant>>>,
    shutdown_events: Mutex<HashMap<Seat, Vec<ShutdownEvent>>>,
    /// First observed start and completion of each seat's lease-loss shutdown.
    lease_stops: Mutex<HashMap<Seat, (tokio::time::Instant, Option<tokio::time::Instant>)>>,
    revision: AtomicU64,
    /// `HGL_ENDED`: key -> seq
    ended: Mutex<HashMap<String, u64>>,
    completions: Mutex<HashMap<String, BTreeSet<hgl_ai_bus::DeliveryStamp>>>,
    completion_cursors: Mutex<HashMap<String, hgl_ai_bus::DeliveryStamp>>,
    /// An older bridge's unstamped `.assign` marker: key -> (seq, KV write time).
    legacy_completions: Mutex<HashMap<String, (u64, i128)>>,
    completion_cursor_down: AtomicBool,
    /// Make the `HGL_ENDED` reads, or writes, fail.
    ended_reads_down: AtomicBool,
    ended_writes_down: AtomicBool,
    ended_put_attempts: AtomicU64,
    ended_read_delay: Mutex<Duration>,
    ended_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    ended_read_held: tokio::sync::Notify,
    /// The next inbox fetch panics.
    inbox_broken: AtomicBool,
    /// Lease refreshes and takes fail as if the hub did not answer.
    refresh_down: AtomicBool,
    /// Lease takes refused while `refresh_down`.
    takes_refused: AtomicU64,
    /// Lease refreshes hang, as when the hub stalls silently.
    refresh_hangs: AtomicBool,
    /// `HGL_LOCKS` max_age in milliseconds; 0 is the protocol's.
    lease_max_age_ms: AtomicU64,
    /// Sends of these kinds fail, each the given number of times more.
    send_failures: Mutex<HashMap<Kind, u64>>,
    unconfirmed_sends: Mutex<HashMap<Kind, u64>>,
    watch: StateWatch,
}

#[derive(Clone, Default)]
pub struct FakeBus(Arc<Inner>);

fn g<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap()
}

impl FakeBus {
    fn pause() -> Arc<Pause> {
        Arc::new(Pause {
            entered: Notify::new(),
            gate: tokio::sync::Semaphore::new(0),
        })
    }

    pub fn pause_host_lookup(&self, fail: bool) -> Arc<Pause> {
        let pause = Self::pause();
        *g(&self.0.host_lookup) = Some((pause.clone(), fail));
        pause
    }

    pub fn pause_refresh(&self, name: &str) -> Arc<Pause> {
        let pause = Self::pause();
        g(&self.0.refresh_pauses).insert(name.into(), pause.clone());
        pause
    }

    pub fn pause_progress(&self) -> Arc<Pause> {
        let pause = Self::pause();
        *g(&self.0.progress) = Some(pause.clone());
        pause
    }

    pub fn fail_next_age_read(&self) {
        self.0.fail_age.store(true, Ordering::SeqCst);
    }

    pub fn age_reads(&self) -> u64 {
        self.0.age_reads.load(Ordering::SeqCst)
    }

    pub fn held_takes(&self) -> u64 {
        self.0.held_takes.load(Ordering::SeqCst)
    }

    /// Observe the initial state and subsequent bus writes. Subscribe before
    /// inspecting the state so an intervening write cannot be missed.
    pub async fn until(&self, what: &str, ready: impl Fn() -> bool) {
        tracing::debug!("waiting for {what}");
        loop {
            let changed = self.0.changed.notified();
            if ready() {
                return;
            }
            changed.await;
        }
    }

    fn schedule(&self, delay: Duration, event: Scheduled) {
        let tx = self.0.schedule.get_or_init(|| {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let inner = Arc::downgrade(&self.0);
            tokio::spawn(async move {
                let mut events = DelayQueue::new();
                loop {
                    tokio::select! {
                        request = rx.recv() => match request {
                            Some((at, event)) => { events.insert_at(event, at); }
                            None => return,
                        },
                        Some(due) = events.next(), if !events.is_empty() => match due.into_inner() {
                            Scheduled::Reply(reply) => { let _ = reply.send(()); }
                            Scheduled::Redeliver(seat, message) => {
                                let Some(inner) = inner.upgrade() else { return };
                                FakeBus(inner).enqueue(seat, *message);
                            }
                        }
                    }
                }
            });
            tx
        });
        tx.send((Instant::now() + delay, event)).unwrap();
    }

    fn reply_after(&self, delay: Duration) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        self.schedule(delay, Scheduled::Reply(tx));
        rx
    }

    pub fn queued(&self, seat: &str) -> usize {
        g(&self.0.queues)
            .get(&Seat::new(seat).unwrap())
            .map_or(0, VecDeque::len)
    }
    pub fn drop_queued(&self, seat: &str, seq: u64) -> bool {
        let mut qs = g(&self.0.queues);
        let Some(q) = qs.get_mut(&Seat::new(seat).unwrap()) else {
            return false;
        };
        let before = q.len();
        q.retain(|(s, ..)| *s != seq);
        let removed = q.len() != before;
        drop(qs);
        if removed {
            self.0.watch.bump();
        }
        removed
    }
    pub fn set_route(&self, event: hgl_ai_proto::routing::RoutingEvent) {
        g(&self.0.routes).insert(event.trigger, event);
    }
    pub fn delivery_decisions(&self) -> Vec<hgl_ai_proto::screen::ScreenLog> {
        g(&self.0.decisions).clone()
    }
    pub fn controller_turns(&self) -> Vec<(Kind, u64)> {
        g(&self.0.controller_turns).clone()
    }
    pub fn turns(&self) -> Vec<hgl_ai_proto::turns::TurnRecord> {
        g(&self.0.turns).clone()
    }
    /// The next `n` event publishes fail before reaching the hub.
    pub fn fail_event_publishes(&self, n: usize) {
        self.0
            .event_publish_failures
            .store(n as u64, Ordering::SeqCst);
    }

    #[cfg(feature = "integration-tests")]
    pub fn remaining_event_failures(&self) -> u64 {
        self.0.event_publish_failures.load(Ordering::SeqCst)
    }

    /// The next `n` event publishes reach the hub but return an error: a lost reply.
    pub fn lose_event_publish_replies(&self, n: usize) {
        self.0
            .event_publish_lost_replies
            .store(n as u64, Ordering::SeqCst);
    }

    /// The next `n` event publishes never return.
    pub fn hang_event_publishes(&self, n: usize) {
        self.0.event_publish_hangs.store(n as u64, Ordering::SeqCst);
    }

    /// Every hub event published, oldest first.
    pub fn events_published(&self) -> Vec<hgl_ai_proto::Event> {
        g(&self.0.events_published)
            .iter()
            .map(|(_, _, event)| event.clone())
            .collect()
    }
    /// The `failed` events published, oldest first.
    pub fn failed_events(&self) -> Vec<hgl_ai_proto::Event> {
        self.events_published()
            .into_iter()
            .filter(|event| event.kind == hgl_ai_proto::EventKind::Failed)
            .collect()
    }
    /// Publish an event as another seat's bridge would, for a controller-batch test.
    pub fn push_event(&self, event: hgl_ai_proto::Event) {
        let seq = self.0.event_seq.fetch_add(1, Ordering::SeqCst) + 1;
        g(&self.0.published_ids).insert(event.id.clone());
        g(&self.0.events_published).push((seq, chrono::Utc::now(), event));
    }
    /// Move a stored event's publication time, for recovery beyond a later bootstrap window.
    pub fn shift_event_time(&self, id: &str, by: chrono::TimeDelta) {
        let mut events = g(&self.0.events_published);
        let mut matching = events.iter_mut().filter(|(_, _, event)| event.id == id);
        let (_, at, _) = matching.next().expect("the stored event");
        *at += by;
        assert!(matching.next().is_none(), "one stable event id");
    }
    /// Every held set recorded for `seat`, oldest first, with the sequences acked then.
    pub fn held_records(&self, seat: &str) -> Vec<HeldRecord> {
        g(&self.0.held)
            .get(&Seat::new(seat).unwrap())
            .cloned()
            .unwrap_or_default()
    }
    /// Seed the watchdog record a previous bridge left for `seat`.
    pub fn set_held_record(&self, seat: &str, rec: hgl_ai_bus::InboxHeld) {
        g(&self.0.held_now).insert(Seat::new(seat).unwrap(), rec);
    }
    /// Refuse every held-record write while `on`.
    pub fn refuse_held_records(&self, on: bool) {
        self.0
            .held_refused
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }
    /// Fail the next `n` held-record writes that drop `seq` from `owed`.
    pub fn fail_removal(&self, seq: u64, n: usize) {
        *g(&self.0.removal_failures) = Some((seq, n));
    }
    /// Fail the next `n` held-record writes that settle `seq`.
    pub fn fail_settling(&self, seq: u64, n: usize) {
        *g(&self.0.settle_failures) = Some((seq, n));
    }
    /// Commit the next `n` held-record writes but report them failed.
    pub fn lose_held_record_replies(&self, n: usize) {
        *g(&self.0.held_lost_replies) = n;
    }
    /// Fail the next `n` held-record reads.
    pub fn fail_held_reads(&self, n: usize) {
        *g(&self.0.held_read_failures) = n;
    }
    /// Take the ack of `seq` but report it failed, once.
    pub fn lose_ack_reply(&self, seq: u64) {
        g(&self.0.lost_acks).insert(seq);
    }
    /// Fail the next `n` acks of `seq` without accepting them.
    #[cfg(feature = "integration-tests")]
    pub fn fail_ack(&self, seq: u64, n: usize) {
        g(&self.0.ack_failures).insert(seq, n);
    }
    /// Fail the next `n` terms of `seq` without accepting them.
    #[cfg(feature = "integration-tests")]
    pub fn fail_term(&self, seq: u64, n: usize) {
        g(&self.0.term_failures).insert(seq, n);
    }
    /// Take the term of `seq` but report it failed, once.
    #[cfg(feature = "integration-tests")]
    pub fn lose_term_reply(&self, seq: u64) {
        g(&self.0.lost_terms).insert(seq);
    }
    /// The durable release record as the hub holds it.
    #[cfg(feature = "integration-tests")]
    pub fn release_record(&self, seat: &str) -> Option<hgl_ai_bus::InboxRelease> {
        g(&self.0.release_now)
            .get(&Seat::new(seat).unwrap())
            .map(|(rec, _)| rec.clone())
    }
    /// The durable release record and CAS revision as the hub holds them.
    #[cfg(feature = "integration-tests")]
    pub fn release_record_with_rev(&self, seat: &str) -> Option<(hgl_ai_bus::InboxRelease, u64)> {
        g(&self.0.release_now)
            .get(&Seat::new(seat).unwrap())
            .cloned()
    }
    /// Return a lagged `(rec, rev)` snapshot from the next `n` `inbox_release_get` calls.
    #[cfg(feature = "integration-tests")]
    pub fn lag_release_reads(&self, rec: hgl_ai_bus::InboxRelease, rev: u64, n: usize) {
        let mut q = g(&self.0.stale_release_reads);
        for _ in 0..n {
            q.push_back((rec.clone(), rev));
        }
    }
    /// Return a lagged `(payload, rev)` snapshot from the next `n`
    /// `inbox_release_notice_get` calls for `(seat, slot)`.
    #[cfg(feature = "integration-tests")]
    pub fn lag_notice_reads(
        &self,
        seat: &str,
        slot: u64,
        payload: Option<hgl_ai_bus::PendingNotice>,
        rev: u64,
        n: usize,
    ) {
        let mut map = g(&self.0.stale_notice_reads);
        let q = map.entry((Seat::new(seat).unwrap(), slot)).or_default();
        for _ in 0..n {
            q.push_back((payload.clone(), rev));
        }
    }
    /// Every committed durable release record written for `seat`, oldest first.
    #[cfg(feature = "integration-tests")]
    pub fn release_records(&self, seat: &str) -> Vec<hgl_ai_bus::InboxRelease> {
        g(&self.0.release_history)
            .get(&Seat::new(seat).unwrap())
            .cloned()
            .unwrap_or_default()
    }
    /// Seed the durable release record a previous bridge left for `seat`, advancing its
    /// CAS revision.
    #[cfg(feature = "integration-tests")]
    pub fn set_release_record(&self, seat: &str, rec: hgl_ai_bus::InboxRelease) -> u64 {
        let rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        g(&self.0.release_now).insert(Seat::new(seat).unwrap(), (rec, rev));
        rev
    }
    /// Seed a signed pending notice payload in `slot` for `seat`, advancing its CAS
    /// revision and returning the written slot revision.
    #[cfg(feature = "integration-tests")]
    pub fn set_release_notice(
        &self,
        seat: &str,
        slot: u64,
        notice: hgl_ai_bus::PendingNotice,
    ) -> u64 {
        let rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        g(&self.0.release_notices).insert((Seat::new(seat).unwrap(), slot), (Some(notice), rev));
        rev
    }
    /// CAS-write `notice` into `slot` as another client (bypassing local pause gates).
    #[cfg(feature = "integration-tests")]
    pub fn set_release_notice_at(
        &self,
        seat: &str,
        slot: u64,
        expected_revision: u64,
        notice: hgl_ai_bus::PendingNotice,
    ) -> Result<u64> {
        let seat = Seat::new(seat).unwrap();
        let mut map = g(&self.0.release_notices);
        let actual_rev = map.get(&(seat.clone(), slot)).map_or(0, |(_, rev)| *rev);
        if actual_rev != expected_revision {
            return Err(BusError::Conflict {
                key: hgl_ai_bus::inbox_release_notice_slot_key(&seat, slot),
                expected: expected_revision,
            });
        }
        let rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        map.insert((seat, slot), (Some(notice), rev));
        Ok(rev)
    }
    /// CAS-purge `slot` as another client (bypassing local pause gates).
    #[cfg(feature = "integration-tests")]
    pub fn purge_release_notice_at(
        &self,
        seat: &str,
        slot: u64,
        expected_revision: u64,
    ) -> Result<u64> {
        let seat = Seat::new(seat).unwrap();
        let mut map = g(&self.0.release_notices);
        let actual_rev = map.get(&(seat.clone(), slot)).map_or(0, |(_, rev)| *rev);
        if actual_rev != expected_revision {
            return Err(BusError::Conflict {
                key: hgl_ai_bus::inbox_release_notice_slot_key(&seat, slot),
                expected: expected_revision,
            });
        }
        let rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        map.insert((seat, slot), (None, rev));
        Ok(rev)
    }
    /// Whether `slot` currently holds a live notice payload for `seat`.
    #[cfg(feature = "integration-tests")]
    pub fn release_notice_live(&self, seat: &str, slot: u64) -> bool {
        g(&self.0.release_notices)
            .get(&(Seat::new(seat).unwrap(), slot))
            .is_some_and(|(n, _)| n.is_some())
    }
    /// Current live notice payload in `slot` for `seat`, if any.
    #[cfg(feature = "integration-tests")]
    pub fn release_notice(&self, seat: &str, slot: u64) -> Option<hgl_ai_bus::PendingNotice> {
        g(&self.0.release_notices)
            .get(&(Seat::new(seat).unwrap(), slot))
            .and_then(|(n, _)| n.clone())
    }
    /// Fail the next `n` `inbox_release_notice_purge` calls.
    #[cfg(feature = "integration-tests")]
    pub fn fail_notice_purges(&self, n: usize) {
        *g(&self.0.release_notice_purge_failures) = n;
    }
    /// Hold every `inbox_release_notice_state` until [`FakeBus::unblock_notice_states`].
    #[cfg(feature = "integration-tests")]
    pub fn hold_notice_states(&self) {
        *g(&self.0.notice_state_gate) = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }
    #[cfg(feature = "integration-tests")]
    pub fn unblock_notice_states(&self) {
        if let Some(s) = g(&self.0.notice_state_gate).take() {
            s.close();
        }
    }
    #[cfg(feature = "integration-tests")]
    pub fn notice_states_held(&self) -> u64 {
        self.0.notice_states_held.load(Ordering::SeqCst)
    }
    /// Hold every `inbox_release_notice_put` until [`FakeBus::unblock_notice_puts`].
    #[cfg(feature = "integration-tests")]
    pub fn hold_notice_puts(&self) {
        *g(&self.0.notice_put_gate) = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }
    #[cfg(feature = "integration-tests")]
    pub fn unblock_notice_puts(&self) {
        if let Some(s) = g(&self.0.notice_put_gate).take() {
            s.close();
        }
    }
    #[cfg(feature = "integration-tests")]
    pub fn notice_puts_held(&self) -> u64 {
        self.0.notice_puts_held.load(Ordering::SeqCst)
    }
    /// Hold every `inbox_release_notice_purge` until [`FakeBus::unblock_notice_purges`].
    #[cfg(feature = "integration-tests")]
    pub fn hold_notice_purges(&self) {
        *g(&self.0.notice_purge_gate) = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }
    #[cfg(feature = "integration-tests")]
    pub fn unblock_notice_purges(&self) {
        if let Some(s) = g(&self.0.notice_purge_gate).take() {
            s.close();
        }
    }
    #[cfg(feature = "integration-tests")]
    pub fn notice_purges_held(&self) -> u64 {
        self.0.notice_purges_held.load(Ordering::SeqCst)
    }
    /// Number of `inbox_release_notice_put` calls made.
    #[cfg(feature = "integration-tests")]
    pub fn release_notice_puts(&self) -> u64 {
        self.0.release_notice_puts.load(Ordering::SeqCst)
    }
    /// Refuse every release-record write while `on`.
    #[cfg(feature = "integration-tests")]
    pub fn refuse_release_records(&self, on: bool) {
        self.0
            .release_refused
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }
    /// Fail the next `n` release-record reads.
    #[cfg(feature = "integration-tests")]
    pub fn fail_release_reads(&self, n: usize) {
        *g(&self.0.release_read_failures) = n;
    }
    /// Commit the next `n` release-record writes but report them failed.
    #[cfg(feature = "integration-tests")]
    pub fn lose_release_write_replies(&self, n: usize) {
        *g(&self.0.release_lost_replies) = n;
    }
    /// Hold every `inbox_release_get` after reading the revision until
    /// [`FakeBus::release_release_gets`].
    pub fn hold_release_gets(&self) {
        *g(&self.0.release_get_gate) = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }
    pub fn release_release_gets(&self) {
        if let Some(s) = g(&self.0.release_get_gate).take() {
            s.close();
        }
    }
    pub fn release_gets_held(&self) -> u64 {
        self.0.release_gets_held.load(Ordering::SeqCst)
    }
    /// Hold every `inbox_release_update` until [`FakeBus::release_release_updates`].
    #[cfg(feature = "integration-tests")]
    pub fn hold_release_updates(&self) {
        *g(&self.0.release_update_gate) = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }
    #[cfg(feature = "integration-tests")]
    pub fn release_release_updates(&self) {
        if let Some(s) = g(&self.0.release_update_gate).take() {
            s.close();
        }
    }
    #[cfg(feature = "integration-tests")]
    pub fn release_updates_held(&self) -> u64 {
        self.0.release_updates_held.load(Ordering::SeqCst)
    }
    /// Commit the next `n` `send_with_id` calls of `kind`, then report them failed.
    #[cfg(feature = "integration-tests")]
    pub fn lose_send_reply(&self, kind: Kind, n: u64) {
        g(&self.0.send_lost_replies).insert(kind, n);
    }
    /// Expire the simulated duplicate window so future `send_with_id` calls with the same
    /// ID would publish a duplicate unless reconciled via `retained_note`.
    #[cfg(feature = "integration-tests")]
    pub fn expire_dup_window(&self) {
        g(&self.0.sent_ids).clear();
    }
    /// Every `send_with_id` call recorded (message id, note), including retries.
    #[cfg(feature = "integration-tests")]
    pub fn sent_id_calls(&self) -> Vec<(String, Note)> {
        g(&self.0.sent_id_calls).clone()
    }
    /// Set the simulated consumer `ack_floor` for `seat`.
    #[cfg(feature = "integration-tests")]
    pub fn set_settled_through(&self, seat: &str, floor: u64) {
        g(&self.0.settled_through).insert(Seat::new(seat).unwrap(), floor);
    }
    /// Fail the next `n` `inbox_settled_through` calls.
    #[cfg(feature = "integration-tests")]
    pub fn fail_settled_through(&self, n: usize) {
        *g(&self.0.settled_through_failures) = n;
    }
    /// The held record as the hub holds it.
    pub fn held_record(&self, seat: &str) -> Option<hgl_ai_bus::InboxHeld> {
        g(&self.0.held_now).get(&Seat::new(seat).unwrap()).cloned()
    }
    pub fn set_precheck_rules(&self, value: String, revision: u64) {
        *g(&self.0.precheck_rules) = Some((value, revision));
    }

    /// Queue `note` for `to` on its ordinary subject; returns its stream sequence.
    pub fn push(&self, to: &str, note: Note) -> u64 {
        let subject = note.subject();
        self.push_with(to, subject, None, note)
    }

    /// Queue `note` for `to` with explicit broker `subject` and optional `msg_id`; returns its sequence.
    pub fn push_with(
        &self,
        to: &str,
        subject: impl Into<String>,
        msg_id: Option<String>,
        note: Note,
    ) -> u64 {
        note.validate().expect("a valid note");
        let seq = self.0.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let subject = subject.into();
        if let Some(id) = &msg_id {
            g(&self.0.retained_notes).push(hgl_ai_bus::StreamNote::with_meta(
                seq,
                subject.clone(),
                Some(id.clone()),
                note.clone(),
            ));
        }
        self.enqueue(Seat::new(to).unwrap(), (seq, 1, subject, msg_id, note, 0));
        seq
    }

    /// Put a simulated `HGL_BUILD` KV entry and return its monotonic revision.
    pub fn put_build_entry(&self, key: &str, value: Vec<u8>) -> u64 {
        let rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        g(&self.0.build_entries)
            .entry(key.to_string())
            .or_default()
            .push((rev, value));
        rev
    }

    /// Record a simulated `HGL_STATE/moved.build.<id>` handoff fence.
    pub fn set_build_move(&self, movement: hgl_ai_proto::build::BuildMove) {
        g(&self.0.build_moves).insert(movement.job.id.clone(), movement);
    }

    /// Configure the coordinator seat name accepted on `hgl.notes.build-recovery.*`.
    pub fn set_coord_seat(&self, coord: Seat) {
        *g(&self.0.coord_seat) = Some(coord);
    }

    /// Set the simulated consumer `ack_floor` for `seat` (also available in unit tests).
    pub fn set_ack_floor(&self, seat: &str, floor: u64) {
        g(&self.0.settled_through).insert(Seat::new(seat).unwrap(), floor);
    }

    /// Deliver again a note sent earlier as `seq` (JetStream redelivering it).
    pub fn redeliver(&self, to: &str, seq: u64, note: Note) {
        self.deliver_again(to, seq, 2, note);
    }

    pub fn deliver_again(&self, to: &str, seq: u64, delivered: u64, note: Note) {
        self.deliver_in_stream(to, 0, seq, delivered, note);
    }

    pub fn deliver_in_stream(&self, to: &str, stream: i128, seq: u64, delivered: u64, note: Note) {
        // A reply published in response to an injected delivery must follow it.
        self.0.seq.fetch_max(seq, Ordering::SeqCst);
        let mut current = g(&self.0.inbox_stream);
        *current = (*current).max(stream);
        drop(current);
        let subject = note.subject();
        self.enqueue(
            Seat::new(to).unwrap(),
            (seq, delivered, subject, None, note, stream),
        );
    }

    /// Who holds the lease `name`.
    pub fn lease_holder(&self, name: &str) -> Option<String> {
        g(&self.0.leases).get(name).map(|(h, _)| h.clone())
    }

    /// When the last write of the lease `name` by its holder was confirmed: the lease expires
    /// `max_age` after it unless refreshed.
    pub fn lease_confirmed_at(&self, name: &str) -> Option<tokio::time::Instant> {
        g(&self.0.confirmed).get(name)?.last().copied()
    }

    pub fn confirmations(&self, name: &str) -> Vec<Instant> {
        g(&self.0.confirmed)[name].clone()
    }

    fn confirm(&self, name: &str) {
        g(&self.0.confirmed)
            .entry(name.into())
            .or_default()
            .push(Instant::now());
        self.0.changed.notify_waiters();
    }

    pub fn record_shutdown(&self, seat: &Seat, event: ShutdownEvent) {
        g(&self.0.shutdown_events)
            .entry(seat.clone())
            .or_default()
            .push(event);
    }

    pub fn shutdown_events(&self, seat: &Seat) -> Vec<ShutdownEvent> {
        g(&self.0.shutdown_events)
            .get(seat)
            .cloned()
            .unwrap_or_default()
    }

    /// The lease `name` goes (its holder released it, or it expired).
    pub fn drop_lease(&self, name: &str) {
        g(&self.0.leases).remove(name);
    }

    /// Another holder takes the lease `name` (as after its expiry): ours is lost.
    pub fn steal_lease(&self, name: &str, holder: &str) {
        let rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        g(&self.0.leases).insert(name.into(), (holder.into(), rev));
    }

    /// Take the lease `name` when it is free, or held by `stale`; under one guard of the
    /// leases, which `refresh_down` is set under: refused while the hub does not answer.
    fn take_lease(&self, name: &str, holder: &str, stale: Option<&str>) -> Result<FakeLease> {
        let mut leases = g(&self.0.leases);
        if self.0.refresh_down.load(Ordering::SeqCst) {
            self.0.takes_refused.fetch_add(1, Ordering::SeqCst);
            self.0.changed.notify_waiters();
            return Err(no_responders());
        }
        if let Some((h, _)) = leases.get(name)
            && Some(h.as_str()) != stale
        {
            self.0.held_takes.fetch_add(1, Ordering::SeqCst);
            self.0.changed.notify_waiters();
            return Err(BusError::Held {
                name: name.into(),
                holder: h.clone(),
                since: "earlier".into(),
            });
        }
        let rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        leases.insert(name.into(), (holder.into(), rev));
        self.confirm(name);
        Ok(FakeLease {
            bus: self.clone(),
            name: name.into(),
            holder: holder.into(),
            token: format!("fake-{rev:024x}"),
            rev,
        })
    }

    fn enqueue(&self, seat: Seat, message: Queued) {
        g(&self.0.queues)
            .entry(seat)
            .or_default()
            .push_back(message);
        self.0.notify.notify_waiters();
        self.0.watch.bump();
    }

    pub fn events(&self, seq: u64) -> Vec<Ev> {
        g(&self.0.events)
            .iter()
            .filter(|(s, _)| *s == seq)
            .map(|(_, e)| e.clone())
            .filter(|e| *e != Ev::Progress)
            .collect()
    }

    pub fn progress_count(&self, seq: u64) -> usize {
        g(&self.0.events)
            .iter()
            .filter(|(s, e)| *s == seq && *e == Ev::Progress)
            .count()
    }

    pub async fn wait_settled(&self, seq: u64) -> Vec<Ev> {
        loop {
            let notified = self.0.settled_notify.notified();
            let evs = self.events(seq);
            if !evs.is_empty() {
                return evs;
            }
            notified.await;
        }
    }

    #[cfg(feature = "integration-tests")]
    pub fn last_ack_attempt(&self, seq: u64) -> Option<u64> {
        g(&self.0.last_ack_attempt).get(&seq).copied()
    }

    #[cfg(feature = "integration-tests")]
    pub async fn applied(&self, warning: &str) {
        self.until("soft-limit decision applied", || {
            g(&self.0.answered).contains(warning)
        })
        .await;
    }

    #[cfg(feature = "integration-tests")]
    pub fn admitted(&self, seq: u64) -> bool {
        g(&self.0.admitted).contains(&seq)
    }

    pub fn progressed(&self, seq: u64) -> bool {
        g(&self.0.events)
            .iter()
            .any(|(s, e)| *s == seq && *e == Ev::Progress)
    }

    pub fn sent(&self) -> Vec<Note> {
        g(&self.0.sent).clone()
    }

    #[cfg(feature = "integration-tests")]
    pub fn provider_turns(&self) -> Vec<ProviderTurnUsage> {
        g(&self.0.provider_turns).clone()
    }

    pub fn quota_refusals(&self) -> Vec<QuotaRefusal> {
        g(&self.0.quota_refusals).clone()
    }

    pub fn usage(&self) -> Vec<UsageRecord> {
        g(&self.0.usage).clone()
    }

    pub fn sent_containing(&self, text: &str) -> Vec<Note> {
        self.sent()
            .into_iter()
            .filter(|n| n.body.contains(text))
            .collect()
    }

    pub fn set_state(&self, k: &str, v: &str) {
        g(&self.0.state).insert(k.into(), v.into());
    }

    pub fn state(&self, k: &str) -> Option<String> {
        g(&self.0.state).get(k).cloned()
    }

    pub fn clear_state(&self, k: &str) {
        g(&self.0.state).remove(k);
    }

    pub fn completed_assignment(&self, seat: &Seat, task: &TaskKey) -> Option<u64> {
        g(&self.0.completion_cursors)
            .get(&ended_key(seat, task))
            .map(|stamp| stamp.seq)
    }

    /// Leave an older bridge's completion without a stream, written at `written`
    /// on the scale of the inbox stream's creation time.
    pub fn put_legacy_completion(&self, seat: &Seat, task: &TaskKey, seq: u64, written: i128) {
        g(&self.0.legacy_completions).insert(ended_key(seat, task), (seq, written));
    }

    #[cfg(feature = "integration-tests")]
    pub fn set_completion_cursor_down(&self, down: bool) {
        self.0.completion_cursor_down.store(down, Ordering::SeqCst);
    }

    #[cfg(feature = "integration-tests")]
    pub fn set_tree_read_down(&self, down: bool) {
        self.0.tree_read_down.store(down, Ordering::SeqCst);
    }

    pub fn set_tree_put_down(&self, down: bool) {
        self.0.tree_put_down.store(down, Ordering::SeqCst);
    }
    #[cfg(feature = "integration-tests")]
    pub fn set_tree_del_down(&self, down: bool) {
        self.0.tree_del_down.store(down, Ordering::SeqCst);
    }

    #[cfg(feature = "integration-tests")]
    pub fn tree_scans(&self) -> u64 {
        self.0.tree_scans.load(Ordering::SeqCst)
    }

    #[cfg(feature = "integration-tests")]
    pub fn set_discard_reads_down(&self, down: bool) {
        self.0.discard_reads_down.store(down, Ordering::SeqCst);
    }

    /// Every `state_get` fails while `down`.
    pub fn set_state_down(&self, down: bool) {
        self.0.state_down.store(down, Ordering::SeqCst);
    }

    /// Fail the next `count` reads of `key`, leaving later reads healthy.
    pub fn fail_state_get(&self, key: &str, count: u64) {
        g(&self.0.state_get_failures).insert(key.into(), count);
    }

    pub fn trees(&self) -> BTreeMap<String, TreeRecord> {
        g(&self.0.trees).clone()
    }

    pub async fn wait_until(&self, mut pred: impl FnMut() -> bool) {
        let mut rx = self.0.watch.subscribe();
        loop {
            rx.borrow_and_update();
            if pred() {
                return;
            }
            rx.changed().await.expect("fake bus state watch");
        }
    }

    /// Hold every `tree_merge` before it reads the record, until [`FakeBus::release_tree_merges`].
    pub fn hold_tree_merges(&self) {
        *g(&self.0.merge_gate) = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }

    pub fn release_tree_merges(&self) {
        if let Some(s) = g(&self.0.merge_gate).take() {
            s.close();
        }
    }

    /// `tree_merge` calls waiting at the gate now.
    pub fn tree_merges_held(&self) -> u64 {
        self.0.merges_held.load(Ordering::SeqCst)
    }

    pub fn last_host(&self) -> Option<HostRecord> {
        g(&self.0.hosts).last().cloned()
    }

    /// Every host record written, oldest first.
    pub fn host_records(&self) -> Vec<HostRecord> {
        g(&self.0.hosts).clone()
    }

    /// Another host's record, as its bridge would write it.
    pub fn put_host(&self, rec: HostRecord) {
        g(&self.0.hosts).push(rec);
    }

    pub fn deleted_hosts(&self) -> Vec<String> {
        g(&self.0.deleted_hosts).clone()
    }

    /// The end recorded in `HGL_ENDED` for `seat` and `repo#issue`.
    pub fn ended(&self, seat: &str, repo: &str, issue: u64) -> Option<u64> {
        let task = TaskKey {
            repo: repo.into(),
            issue,
        };
        g(&self.0.ended)
            .get(&ended_key(&Seat::new(seat).unwrap(), &task))
            .copied()
    }

    /// The next `n` sends of `kind` fail as if the hub did not answer; nothing is sent.
    pub fn fail_sends(&self, kind: Kind, n: u64) {
        g(&self.0.send_failures).insert(kind, n);
    }

    /// The next `n` receipt sends of `kind` are stored, but their acknowledgement is lost.
    pub fn unconfirm_sends(&self, kind: Kind, n: u64) {
        g(&self.0.unconfirmed_sends).insert(kind, n);
    }

    /// `HGL_ENDED` reads, and writes, fail (`true`) or work.
    pub fn ended_down(&self, reads: bool, writes: bool) {
        self.0.ended_reads_down.store(reads, Ordering::SeqCst);
        self.0.ended_writes_down.store(writes, Ordering::SeqCst);
    }

    pub fn ended_put_attempts(&self) -> u64 {
        self.0.ended_put_attempts.load(Ordering::SeqCst)
    }

    pub fn hold_ended_reads(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *g(&self.0.ended_gate) = Some(gate.clone());
        gate
    }

    #[cfg(feature = "integration-tests")]
    pub async fn ended_read_held(&self) {
        self.0.ended_read_held.notified().await;
    }

    #[cfg(feature = "integration-tests")]
    pub fn delay_ended_reads(&self, delay: Duration) {
        *g(&self.0.ended_read_delay) = delay;
    }

    /// Lease refreshes and takes fail without an answer (`true`), as in a partition, or
    /// work. Set under the leases' lock, which a refresh or take checks it under: once this
    /// returns none started before it can still succeed.
    pub fn refresh_down(&self, down: bool) {
        let _leases = g(&self.0.leases);
        self.0.refresh_down.store(down, Ordering::SeqCst);
    }

    /// How many lease takes were refused while the hub did not answer.
    pub fn lease_takes_refused(&self) -> u64 {
        self.0.takes_refused.load(Ordering::SeqCst)
    }

    /// Lease refreshes hang (`true`) until it is cleared, or work. Set under the leases'
    /// lock, which a refresh checks it under again after waiting: once this returns no
    /// refresh that has not yet taken the lock answers.
    pub fn refresh_hangs(&self, hang: bool) -> HashMap<String, tokio::time::Instant> {
        let _leases = g(&self.0.leases);
        self.0.refresh_hangs.store(hang, Ordering::SeqCst);
        if !hang {
            self.0.resumed.notify_waiters();
        }
        g(&self.0.confirmed)
            .iter()
            .map(|(name, times)| (name.clone(), *times.last().unwrap()))
            .collect()
    }

    pub fn lease_stops(
        &self,
    ) -> HashMap<Seat, (tokio::time::Instant, Option<tokio::time::Instant>)> {
        g(&self.0.lease_stops).clone()
    }

    /// The `max_age` of `HGL_LOCKS` the bridge reads.
    pub fn set_lease_max_age(&self, d: Duration) {
        self.0
            .lease_max_age_ms
            .store(d.as_millis() as u64, Ordering::SeqCst);
    }

    /// Make the next inbox fetch panic, ending the bridge's fetcher.
    pub fn break_inbox(&self) {
        self.0.inbox_broken.store(true, Ordering::SeqCst);
    }

    fn ended_up(&self, flag: &AtomicBool) -> Result<()> {
        if flag.load(Ordering::SeqCst) {
            return Err(BusError::Nats("HGL_ENDED: no responders".into()));
        }
        Ok(())
    }
}

impl Registry for FakeBus {
    async fn tree_put(&self, rec: &TreeRecord) -> Result<()> {
        if self.0.tree_put_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        g(&self.0.trees).insert(rec.key(), rec.clone());
        self.0.changed.notify_waiters();
        Ok(())
    }
    async fn tree_merge(&self, rec: &TreeRecord) -> Result<TreeRecord> {
        if self.0.tree_put_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        let gate = g(&self.0.merge_gate).clone();
        if let Some(s) = gate {
            self.0.merges_held.fetch_add(1, Ordering::SeqCst);
            let _ = s.acquire().await;
            self.0.merges_held.fetch_sub(1, Ordering::SeqCst);
        }
        let mut trees = g(&self.0.trees);
        let mut merged = rec.clone();
        if let Some(held) = trees.get(&rec.key()) {
            merged.merge_held(held);
        }
        trees.insert(rec.key(), merged.clone());
        Ok(merged)
    }
    async fn tree_del(&self, key: &str) -> Result<()> {
        g(&self.0.trees).remove(key);
        Ok(())
    }
    async fn tree_del_of(&self, rec: &TreeRecord) -> Result<()> {
        let mut trees = g(&self.0.trees);
        if trees
            .get(&rec.key())
            .is_some_and(|h| (&h.created_at, h.seq) == (&rec.created_at, rec.seq))
        {
            trees.remove(&rec.key());
        }
        Ok(())
    }
    async fn trees(&self) -> Result<Vec<TreeRecord>> {
        self.0.tree_scans.fetch_add(1, Ordering::SeqCst);
        Ok(g(&self.0.trees).values().cloned().collect())
    }
}

impl InboxBus for FakeBus {
    type Inbox = FakeInbox;
    type Delivery = FakeDelivery;
    fn delivery_queued(&self, seq: u64) {
        g(&self.0.admitted).insert(seq);
        self.0.changed.notify_waiters();
    }
    async fn inbox(&self, seat: &Seat) -> Result<FakeInbox> {
        Ok(FakeInbox {
            bus: self.clone(),
            seat: seat.clone(),
        })
    }
    async fn routing_last(&self, seq: u64) -> Result<Option<hgl_ai_proto::routing::RoutingEvent>> {
        Ok(g(&self.0.routes).get(&seq).cloned())
    }
    async fn screen_delivery(&self, log: &hgl_ai_proto::screen::ScreenLog) -> Result<()> {
        g(&self.0.decisions).push(log.clone());
        Ok(())
    }
    async fn inbox_held(&self, seat: &Seat, rec: &hgl_ai_bus::InboxHeld) -> Result<()> {
        if self
            .0
            .held_refused
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(BusError::Nats("held record refused".into()));
        }
        let listed = g(&self.0.held_now).get(seat).is_some_and(|now| {
            g(&self.0.removal_failures).is_some_and(|(seq, n)| {
                n > 0 && now.owed.contains(&seq) && !rec.owed.contains(&seq)
            })
        });
        if listed {
            if let Some((_, n)) = g(&self.0.removal_failures).as_mut() {
                *n -= 1;
            }
            return Err(BusError::Nats("removal refused".into()));
        }
        if let Some((seq, n)) = g(&self.0.settle_failures).as_mut()
            && *n > 0
            && rec.settling.contains_key(seq)
        {
            *n -= 1;
            return Err(BusError::Nats("settling refused".into()));
        }
        let acked = g(&self.0.events)
            .iter()
            .filter(|(_, e)| *e == Ev::Ack)
            .map(|(s, _)| *s)
            .collect();
        g(&self.0.held)
            .entry(seat.clone())
            .or_default()
            .push((rec.clone(), acked));
        g(&self.0.held_now).insert(seat.clone(), rec.clone());
        let mut lost = g(&self.0.held_lost_replies);
        if *lost > 0 {
            *lost -= 1;
            return Err(BusError::Nats("held record reply lost".into()));
        }
        Ok(())
    }
    async fn inbox_held_get(&self, seat: &Seat) -> Result<hgl_ai_bus::InboxHeld> {
        let mut failures = g(&self.0.held_read_failures);
        if *failures > 0 {
            *failures -= 1;
            return Err(BusError::Nats("held record unreadable".into()));
        }
        drop(failures);
        Ok(g(&self.0.held_now).get(seat).cloned().unwrap_or_default())
    }
    async fn inbox_release_update(
        &self,
        seat: &Seat,
        rec: &hgl_ai_bus::InboxRelease,
        expected_revision: u64,
    ) -> Result<u64> {
        let gate = g(&self.0.release_update_gate).clone();
        if let Some(s) = gate {
            self.0.release_updates_held.fetch_add(1, Ordering::SeqCst);
            self.0.changed.notify_waiters();
            let _ = s.acquire().await;
            self.0.release_updates_held.fetch_sub(1, Ordering::SeqCst);
        }
        if self.0.release_refused.load(Ordering::SeqCst) {
            return Err(BusError::Nats("release record refused".into()));
        }
        let encoded_len = hgl_ai_bus::encoded_inbox_release_size(seat, rec)?;
        if encoded_len > hgl_ai_bus::RELEASE_FENCE_LIMIT {
            return Err(BusError::Nats(format!(
                "state {} would be {encoded_len} bytes; the release fence limit is {}",
                hgl_ai_bus::inbox_release_key(seat),
                hgl_ai_bus::RELEASE_FENCE_LIMIT
            )));
        }
        let mut map = g(&self.0.release_now);
        let actual_rev = map.get(seat).map_or(0, |(_, rev)| *rev);
        if actual_rev != expected_revision {
            return Err(BusError::Conflict {
                key: hgl_ai_bus::inbox_release_key(seat),
                expected: expected_revision,
            });
        }
        let new_rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        map.insert(seat.clone(), (rec.clone(), new_rev));
        drop(map);
        self.0.changed.notify_waiters();
        g(&self.0.release_history)
            .entry(seat.clone())
            .or_default()
            .push(rec.clone());
        let mut lost = g(&self.0.release_lost_replies);
        if *lost > 0 {
            *lost -= 1;
            return Err(BusError::Nats("release record reply lost".into()));
        }
        Ok(new_rev)
    }
    async fn inbox_release_get(&self, seat: &Seat) -> Result<(hgl_ai_bus::InboxRelease, u64)> {
        {
            let mut failures = g(&self.0.release_read_failures);
            if *failures > 0 {
                *failures -= 1;
                return Err(BusError::Nats("release record unreadable".into()));
            }
        }
        let snapshot = if let Some(stale) = g(&self.0.stale_release_reads).pop_front() {
            stale
        } else {
            g(&self.0.release_now)
                .get(seat)
                .cloned()
                .unwrap_or_else(|| (hgl_ai_bus::InboxRelease::default(), 0))
        };
        let gate = g(&self.0.release_get_gate).clone();
        if let Some(s) = gate {
            self.0.release_gets_held.fetch_add(1, Ordering::SeqCst);
            self.0.changed.notify_waiters();
            let _ = s.acquire().await;
            self.0.release_gets_held.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(snapshot)
    }
    async fn inbox_release_notice_state(&self, seat: &Seat, slot: u64) -> Result<(bool, u64)> {
        let gate = g(&self.0.notice_state_gate).clone();
        if let Some(s) = gate {
            self.0.notice_states_held.fetch_add(1, Ordering::SeqCst);
            let _ = s.acquire().await;
            self.0.notice_states_held.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(g(&self.0.release_notices)
            .get(&(seat.clone(), slot))
            .map_or((false, 0), |(n, rev)| (n.is_some(), *rev)))
    }
    async fn inbox_release_notice_put(
        &self,
        seat: &Seat,
        slot: u64,
        expected_revision: u64,
        notice: &hgl_ai_bus::PendingNotice,
    ) -> Result<u64> {
        let gate = g(&self.0.notice_put_gate).clone();
        if let Some(s) = gate {
            self.0.notice_puts_held.fetch_add(1, Ordering::SeqCst);
            let _ = s.acquire().await;
            self.0.notice_puts_held.fetch_sub(1, Ordering::SeqCst);
        }
        if self.0.release_refused.load(Ordering::SeqCst) {
            return Err(BusError::Nats("release notice refused".into()));
        }
        let len = serde_json::to_vec(notice)
            .map_err(|e| BusError::Nats(e.to_string()))?
            .len();
        if len + 512 > hgl_ai_bus::RELEASE_VALUE_LIMIT {
            return Err(BusError::Nats(format!(
                "release notice {} exceeds RELEASE_VALUE_LIMIT",
                notice.id
            )));
        }
        let mut map = g(&self.0.release_notices);
        let actual_rev = map.get(&(seat.clone(), slot)).map_or(0, |(_, rev)| *rev);
        if actual_rev != expected_revision {
            return Err(BusError::Conflict {
                key: hgl_ai_bus::inbox_release_notice_slot_key(seat, slot),
                expected: expected_revision,
            });
        }
        let new_rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.release_notice_puts.fetch_add(1, Ordering::SeqCst);
        map.insert((seat.clone(), slot), (Some(notice.clone()), new_rev));
        Ok(new_rev)
    }
    async fn inbox_release_notice_get(
        &self,
        seat: &Seat,
        slot: u64,
        notice_id: &str,
    ) -> Result<(Option<hgl_ai_bus::PendingNotice>, u64)> {
        {
            let mut failures = g(&self.0.release_read_failures);
            if *failures > 0 {
                *failures -= 1;
                return Err(BusError::Nats("release notice unreadable".into()));
            }
        }
        let (payload, rev) = if let Some(stale) = g(&self.0.stale_notice_reads)
            .get_mut(&(seat.clone(), slot))
            .and_then(VecDeque::pop_front)
        {
            stale
        } else {
            g(&self.0.release_notices)
                .get(&(seat.clone(), slot))
                .cloned()
                .unwrap_or((None, 0))
        };
        Ok((payload.filter(|n| n.id == notice_id), rev))
    }
    async fn inbox_release_notice_purge(
        &self,
        seat: &Seat,
        slot: u64,
        expected_revision: u64,
    ) -> Result<u64> {
        let gate = g(&self.0.notice_purge_gate).clone();
        if let Some(s) = gate {
            self.0.notice_purges_held.fetch_add(1, Ordering::SeqCst);
            let _ = s.acquire().await;
            self.0.notice_purges_held.fetch_sub(1, Ordering::SeqCst);
        }
        {
            let mut failures = g(&self.0.release_notice_purge_failures);
            if *failures > 0 {
                *failures -= 1;
                return Err(BusError::Nats("release notice purge failed".into()));
            }
        }
        let mut map = g(&self.0.release_notices);
        let actual_rev = map.get(&(seat.clone(), slot)).map_or(0, |(_, rev)| *rev);
        if actual_rev != expected_revision {
            return Err(BusError::Conflict {
                key: hgl_ai_bus::inbox_release_notice_slot_key(seat, slot),
                expected: expected_revision,
            });
        }
        let new_rev = self.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
        map.insert((seat.clone(), slot), (None, new_rev));
        Ok(new_rev)
    }
    async fn cleanup_position(&self) -> Result<(i128, u64)> {
        Ok((*g(&self.0.inbox_stream), self.0.seq.load(Ordering::SeqCst)))
    }
    async fn inbox_progress(&self, seat: &Seat) -> Result<hgl_ai_bus::DeliveryStamp> {
        let seq = self.inbox_settled_through(seat).await?.unwrap_or_default();
        Ok(hgl_ai_bus::DeliveryStamp {
            seq,
            stream_created: *g(&self.0.inbox_stream),
        })
    }
    async fn inbox_settled_through(&self, seat: &Seat) -> Result<Option<u64>> {
        let mut failures = g(&self.0.settled_through_failures);
        if *failures > 0 {
            *failures -= 1;
            return Err(BusError::Nats("consumer info unavailable".into()));
        }
        drop(failures);
        Ok(g(&self.0.settled_through).get(seat).copied())
    }
    async fn retained_note(
        &self,
        recipient: &Seat,
        from: u64,
        msg_id: &str,
    ) -> Result<Option<u64>> {
        Ok(g(&self.0.retained_notes)
            .iter()
            .find(|n| {
                &n.note.recipient == recipient
                    && n.seq >= from
                    && n.msg_id.as_deref() == Some(msg_id)
            })
            .map(|n| n.seq))
    }
    async fn retained_note_on(
        &self,
        subject: &str,
        from: u64,
        msg_id: &str,
    ) -> Result<Option<hgl_ai_bus::StreamNote>> {
        if msg_id.starts_with("assign-drop/") && self.0.discard_reads_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        Ok(g(&self.0.retained_notes)
            .iter()
            .find(|n| n.subject == subject && n.seq >= from && n.msg_id.as_deref() == Some(msg_id))
            .cloned())
    }
    async fn resolve_build_delivery(&self, delivery: &FakeDelivery) -> Result<BuildDelivery> {
        use hgl_ai_proto::build::{
            BuildRecovery, ReceiptCheck, completion_delivery_key, run_key,
            validate_protected_builder_receipt,
        };
        let is_protected_builder_receipt = delivery.subject
            == delivery.note.recipient.builder_subject()
            && delivery.note.kind == Kind::Receipt;
        let is_protected_recovery =
            delivery.subject == delivery.note.recipient.build_recovery_subject();
        if !is_protected_builder_receipt && !is_protected_recovery {
            return Ok(BuildDelivery::Other);
        }
        let item = hgl_ai_bus::StreamNote::with_meta(
            delivery.seq,
            delivery.subject.clone(),
            delivery.msg_id.clone(),
            delivery.note.clone(),
        );
        let coord = g(&self.0.coord_seat)
            .clone()
            .unwrap_or_else(|| Seat::new(&hgl_ai_config::Github::default().coord_seat).unwrap());
        let check = if is_protected_builder_receipt {
            match validate_protected_builder_receipt(&delivery.note) {
                Ok(s) => {
                    let movement = g(&self.0.build_moves).get(&s.id).cloned();
                    hgl_ai_bus::validate_protected_builder_receipt_delivery(
                        &item,
                        delivery.msg_id.as_deref(),
                        None,
                        movement.as_ref(),
                    )
                }
                Err(why) => ReceiptCheck::Invalid(why),
            }
        } else {
            match serde_json::from_str::<BuildRecovery>(delivery.note.body.trim()) {
                Ok(BuildRecovery::Expired { ref job, .. }) => {
                    let movement = g(&self.0.build_moves).get(&job.id).cloned();
                    hgl_ai_bus::validate_build_recovery_expired(
                        &item,
                        delivery.msg_id.as_deref(),
                        &coord,
                        None,
                        movement.as_ref(),
                    )
                }
                Ok(BuildRecovery::CompletionRef {
                    delivery: del_seq,
                    run_rev,
                    completion_rev,
                    ref job,
                    ..
                }) => {
                    let movement = g(&self.0.build_moves).get(&job.id).cloned();
                    let entries = g(&self.0.build_entries);
                    let rk = run_key(&job.id);
                    let run_at_rev = entries
                        .get(&rk)
                        .and_then(|v| v.iter().find(|(r, _)| *r == run_rev))
                        .map(|(_, b)| b.clone());
                    let latest_run = entries.get(&rk).and_then(|v| v.last()).cloned();
                    let ck = completion_delivery_key(del_seq);
                    let comp_at_rev = entries
                        .get(&ck)
                        .and_then(|v| v.iter().find(|(r, _)| *r == completion_rev))
                        .map(|(_, b)| b.clone());
                    drop(entries);
                    hgl_ai_bus::validate_build_recovery_completion_ref(
                        &item,
                        delivery.msg_id.as_deref(),
                        &coord,
                        None,
                        movement.as_ref(),
                        run_at_rev.as_deref(),
                        latest_run.as_ref().map(|(r, b)| (*r, b.as_slice())),
                        comp_at_rev.as_deref(),
                    )
                }
                Err(_) => ReceiptCheck::Invalid("invalid build-recovery payload".into()),
            }
        };
        Ok(match check {
            ReceiptCheck::Valid(resolved) => BuildDelivery::Resolved(resolved),
            ReceiptCheck::Invalid(why) => BuildDelivery::Rejected(why),
        })
    }
    async fn send_with_id(&self, note: &Note, id: &str) -> Result<()> {
        note.validate().map_err(BusError::Proto)?;
        g(&self.0.sent_id_calls).push((id.to_string(), note.clone()));
        self.0.watch.bump();
        if let Some(n) = g(&self.0.send_failures)
            .get_mut(&note.kind)
            .filter(|n| **n > 0)
        {
            *n -= 1;
            return Err(BusError::Unreachable {
                url: "fake".into(),
                reason: "send failed".into(),
            });
        }
        if g(&self.0.sent_ids).insert(id.to_string()) {
            let seq = self.0.seq.fetch_add(1, Ordering::SeqCst) + 1;
            g(&self.0.sent).push(note.clone());
            self.0.changed.notify_waiters();
            g(&self.0.retained_notes).push(hgl_ai_bus::StreamNote::with_meta(
                seq,
                note.subject(),
                Some(id.to_string()),
                note.clone(),
            ));
            self.0.watch.bump();
        }
        if let Some(n) = g(&self.0.send_lost_replies)
            .get_mut(&note.kind)
            .filter(|n| **n > 0)
        {
            *n -= 1;
            return Err(BusError::Unreachable {
                url: "fake".into(),
                reason: "send reply lost".into(),
            });
        }
        Ok(())
    }
}

impl LeaseBus for FakeBus {
    type Lease = FakeLease;
    fn seat_lease_stop(&self, seat: &Seat, finished: bool) {
        let mut stops = g(&self.0.lease_stops);
        if finished {
            self.record_shutdown(seat, ShutdownEvent::Finished);
            if let Some((_, end)) = stops.get_mut(seat) {
                end.get_or_insert_with(tokio::time::Instant::now);
            }
        } else {
            stops
                .entry(seat.clone())
                .or_insert_with(|| (tokio::time::Instant::now(), None));
        }
        self.0.changed.notify_waiters();
    }
    async fn lease_max_age(&self) -> Result<Duration> {
        self.0.age_reads.fetch_add(1, Ordering::SeqCst);
        if self.0.fail_age.swap(false, Ordering::SeqCst) {
            return Err(no_responders());
        }
        Ok(match self.0.lease_max_age_ms.load(Ordering::SeqCst) {
            0 => hgl_ai_bus::LOCKS_MAX_AGE,
            ms => Duration::from_millis(ms),
        })
    }
    async fn lock_acquire(&self, name: &str, holder: &str) -> Result<FakeLease> {
        self.take_lease(name, holder, None)
    }
    async fn lock_take_over(&self, name: &str, holder: &str, stale: &str) -> Result<FakeLease> {
        self.take_lease(name, holder, Some(stale))
    }
}

impl CheckoutBus for FakeBus {
    async fn deregister_if(
        &self,
        key: &str,
        matches: impl FnOnce(&TreeRecord) -> bool + Send,
    ) -> Result<()> {
        if self.0.tree_del_down.load(Ordering::SeqCst)
            || self.0.tree_read_down.load(Ordering::SeqCst)
        {
            return Err(no_responders());
        }
        let mut trees = g(&self.0.trees);
        if trees
            .get(key)
            .is_some_and(|record| record.key() == key && matches(record))
        {
            trees.remove(key);
        }
        drop(trees);
        self.0.watch.bump();
        Ok(())
    }

    async fn tree_record(&self, key: &str) -> Result<Option<TreeRecord>> {
        if self.0.tree_read_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        Ok(g(&self.0.trees).get(key).cloned())
    }
}

impl StateRead for FakeBus {
    async fn state_get(&self, key: &str) -> Result<Option<String>> {
        if self.0.state_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        let mut failures = g(&self.0.state_get_failures);
        if let Some(remaining) = failures.get_mut(key)
            && *remaining > 0
        {
            *remaining -= 1;
            return Err(no_responders());
        }
        drop(failures);
        Ok(g(&self.0.state).get(key).cloned())
    }
}

impl PromptBus for FakeBus {
    async fn precheck_rules_get(&self) -> Result<Option<(String, u64)>> {
        Ok(g(&self.0.precheck_rules).clone())
    }
    async fn hosts(&self) -> Result<Vec<HostRecord>> {
        let hosts = g(&self.0.hosts);
        let mut latest: BTreeMap<String, HostRecord> = BTreeMap::new();
        for h in hosts.iter() {
            latest.insert(h.key(), h.clone());
        }
        Ok(latest.into_values().collect())
    }
}

impl EventBus for FakeBus {
    fn soft_limit_applied(&self, warning: &str) {
        g(&self.0.answered).insert(warning.to_owned());
        self.0.changed.notify_waiters();
    }
    async fn publish_event(&self, event: &hgl_ai_proto::Event) -> Result<()> {
        event.check().map_err(|e| BusError::Nats(e.to_string()))?;
        if take_one(&self.0.event_publish_hangs) {
            std::future::pending::<()>().await;
        }
        if take_one(&self.0.event_publish_failures) {
            return Err(BusError::Unreachable {
                url: "fake".into(),
                reason: "event publish failed".into(),
            });
        }
        let mut ids = g(&self.0.published_ids);
        if !ids.insert(event.id.clone()) {
            return Ok(());
        }
        let seq = self.0.event_seq.fetch_add(1, Ordering::SeqCst) + 1;
        g(&self.0.events_published).push((seq, chrono::Utc::now(), event.clone()));
        self.0.changed.notify_waiters();
        if take_one(&self.0.event_publish_lost_replies) {
            return Err(BusError::Unreachable {
                url: "fake".into(),
                reason: "event publish reply lost".into(),
            });
        }
        Ok(())
    }
}

impl NoteBus for FakeBus {
    async fn send(&self, note: &Note) -> Result<()> {
        note.validate().map_err(BusError::Proto)?;
        if let Some(n) = g(&self.0.send_failures)
            .get_mut(&note.kind)
            .filter(|n| **n > 0)
        {
            *n -= 1;
            return Err(BusError::Unreachable {
                url: "fake".into(),
                reason: "send failed".into(),
            });
        }
        g(&self.0.sent).push(note.clone());
        self.0.changed.notify_waiters();
        self.0.watch.bump();
        Ok(())
    }
    async fn send_receipt(
        &self,
        note: &Note,
    ) -> std::result::Result<hgl_ai_bus::SendReceipt, hgl_ai_bus::NoteSendError> {
        note.validate().map_err(BusError::Proto)?;
        if let Some(n) = g(&self.0.send_failures)
            .get_mut(&note.kind)
            .filter(|n| **n > 0)
        {
            *n -= 1;
            return Err(BusError::Unreachable {
                url: "fake".into(),
                reason: "send failed".into(),
            }
            .into());
        }
        g(&self.0.sent).push(note.clone());
        self.0.changed.notify_waiters();
        self.0.watch.bump();
        // The note is stored, but its acknowledgement is lost.
        if let Some(n) = g(&self.0.unconfirmed_sends)
            .get_mut(&note.kind)
            .filter(|n| **n > 0)
        {
            *n -= 1;
            return Err(hgl_ai_bus::NoteSendError::Unconfirmed(
                BusError::Unreachable {
                    url: "fake".into(),
                    reason: "no acknowledgement".into(),
                },
            ));
        }
        let seq = self.0.seq.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(hgl_ai_bus::SendReceipt {
            seq,
            duplicate: false,
        })
    }
}

impl CompletionBus for FakeBus {
    async fn screen_turn(&self, trigger: Kind, seq: u64) -> Result<()> {
        g(&self.0.controller_turns).push((trigger, seq));
        Ok(())
    }
    async fn provider_turn(&self, event: &ProviderTurnUsage, _turn_id: &str) -> Result<()> {
        g(&self.0.provider_turns).push(event.clone());
        Ok(())
    }
    async fn turn_put(&self, rec: &hgl_ai_proto::turns::TurnRecord) -> Result<()> {
        rec.validate().map_err(BusError::Nats)?;
        g(&self.0.turns).push(rec.clone());
        Ok(())
    }
}

impl TaskBus for FakeBus {
    async fn completed_in_stream(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> Result<bool> {
        self.ended_up(&self.0.ended_reads_down)?;
        Ok(g(&self.0.completions)
            .get(&ended_key(seat, task))
            .is_some_and(|stamps| stamps.contains(&delivery)))
    }
    async fn repair_tree_assignment(&self, observed: &TreeRecord, seq: u64) -> Result<()> {
        if self.0.tree_put_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        if let Some(rec) = g(&self.0.trees).get_mut(&observed.key())
            && rec.seq == observed.seq
            && rec.created_at == observed.created_at
            && rec.notes_stream == observed.notes_stream
            && (rec.assign_done_stream, rec.assign_done_seq) < (observed.notes_stream, Some(seq))
        {
            rec.assign_done_stream = observed.notes_stream;
            rec.assign_done_seq = Some(seq);
        }
        self.0.watch.bump();
        Ok(())
    }
    async fn legacy_completion(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> Result<bool> {
        self.ended_up(&self.0.ended_reads_down)?;
        let live = *g(&self.0.inbox_stream) == delivery.stream_created;
        Ok(live
            && g(&self.0.legacy_completions)
                .get(&ended_key(seat, task))
                .is_some_and(|&(seq, written)| {
                    seq == delivery.seq && written >= delivery.stream_created
                }))
    }
    async fn assign_done_put(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> Result<()> {
        self.ended_up(&self.0.ended_writes_down)?;
        g(&self.0.completions)
            .entry(ended_key(seat, task))
            .or_default()
            .insert(delivery);
        self.ended_up(&self.0.completion_cursor_down)?;
        g(&self.0.completion_cursors)
            .entry(ended_key(seat, task))
            .and_modify(|cursor| *cursor = (*cursor).max(delivery))
            .or_insert(delivery);
        self.0.watch.bump();
        Ok(())
    }
    async fn ended_get(&self, seat: &Seat, task: &TaskKey) -> Result<Option<u64>> {
        let gate = g(&self.0.ended_gate).clone();
        if let Some(gate) = gate {
            self.0.ended_read_held.notify_one();
            gate.acquire().await.unwrap().forget();
        }
        let delay = *g(&self.0.ended_read_delay);
        if !delay.is_zero() {
            self.reply_after(delay).await.unwrap();
        }
        self.ended_up(&self.0.ended_reads_down)?;
        Ok(g(&self.0.ended).get(&ended_key(seat, task)).copied())
    }
    async fn ended_put(&self, seat: &Seat, task: &TaskKey, seq: u64) -> Result<()> {
        self.0.ended_put_attempts.fetch_add(1, Ordering::SeqCst);
        self.0.watch.bump();
        self.ended_up(&self.0.ended_writes_down)?;
        let mut e = g(&self.0.ended);
        let v = e.entry(ended_key(seat, task)).or_insert(seq);
        *v = (*v).max(seq);
        drop(e);
        self.0.watch.bump();
        Ok(())
    }
}

impl HistoryBus for FakeBus {
    async fn history_events(
        &self,
        filter: &str,
        since: chrono::DateTime<chrono::Utc>,
        max: usize,
    ) -> Result<Vec<(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)>> {
        if self.0.state_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        let rows: Vec<_> = g(&self.0.events_published)
            .iter()
            .filter(|(_, at, event)| *at >= since && event.kind.subject() == filter)
            .cloned()
            .collect();
        let skip = rows.len().saturating_sub(max);
        Ok(rows.into_iter().skip(skip).collect())
    }
    async fn event_after(
        &self,
        filter: &str,
        after: u64,
    ) -> Result<Option<(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)>> {
        if self.0.state_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        Ok(g(&self.0.events_published)
            .iter()
            .find(|(seq, _, event)| *seq > after && event.kind.subject() == filter)
            .cloned())
    }
    async fn state_put(&self, key: &str, value: &str) -> Result<()> {
        if self.0.state_down.load(Ordering::SeqCst) {
            return Err(no_responders());
        }
        g(&self.0.state).insert(key.into(), value.into());
        Ok(())
    }
}

impl HostBus for FakeBus {
    async fn host_put(&self, rec: &HostRecord) -> Result<()> {
        g(&self.0.hosts).push(rec.clone());
        self.0.changed.notify_waiters();
        Ok(())
    }
    async fn power_event(
        &self,
        _: &str,
        _: hgl_ai_bus::power::Presence,
        _: hgl_ai_bus::power::PowerEvent,
    ) -> Result<hgl_ai_proto::Power> {
        unreachable!("legacy host")
    }
    async fn power_salvage(
        &self,
        _: &str,
        _: &str,
        _: &Seat,
    ) -> Result<Vec<(String, hgl_ai_bus::power::DisplacedTree)>> {
        Ok(vec![])
    }
    async fn power_salvaged(&self, _: &str, _: &hgl_ai_bus::power::DisplacedTree) -> Result<()> {
        Ok(())
    }
    async fn power_exit(&self, _: &str) -> Result<()> {
        unreachable!("legacy host")
    }
    async fn host_del(&self, host: &str) -> Result<()> {
        g(&self.0.deleted_hosts).push(host.to_string());
        Ok(())
    }
    async fn host_del_if_unchanged(&self, rec: &HostRecord) -> Result<()> {
        let key = rec.key();
        let mut hosts = g(&self.0.hosts);
        if hosts.iter().rev().find(|h| h.key() == key) == Some(rec) {
            hosts.retain(|h| h.key() != key);
        }
        Ok(())
    }
    async fn bridge_host(&self, seat: &Seat) -> Result<Option<String>> {
        let host = {
            let hosts = g(&self.0.hosts);
            let mut latest = BTreeMap::new();
            for h in hosts.iter() {
                latest.insert(h.key(), h);
            }
            latest
                .values()
                .find(|h| h.seats.iter().any(|s| &s.seat == seat))
                .map(|h| h.host.clone())
        };
        let gate = g(&self.0.host_lookup).take();
        if let Some((pause, fail)) = gate {
            pause.wait().await;
            if fail {
                return Err(no_responders());
            }
        }
        Ok(host)
    }
    async fn usage_put(&self, rec: UsageRecord) -> Result<()> {
        g(&self.0.usage).push(rec);
        self.0.watch.bump();
        Ok(())
    }
    async fn quota_refusal(&self, event: &QuotaRefusal, turn_id: &str) -> Result<()> {
        g(&self.0.quota_refusals).push(event.clone());
        self.0.watch.bump();
        self.publish_event_best_effort(hgl_ai_proto::Event::for_refusal(turn_id, event))
            .await;
        Ok(())
    }
}

impl BusApi for FakeBus {}

fn no_responders() -> BusError {
    BusError::Nats("HGL_LOCKS: no responders".into())
}

pub struct FakeLease {
    bus: FakeBus,
    name: String,
    holder: String,
    token: String,
    rev: u64,
}

impl FakeLease {
    /// One refresh under the leases' guard; `None` when it hangs again.
    fn refresh_once(&mut self) -> Option<Result<()>> {
        let mut leases = g(&self.bus.0.leases);
        if self.bus.0.refresh_hangs.load(Ordering::SeqCst) {
            return None;
        }
        if self.bus.0.refresh_down.load(Ordering::SeqCst) {
            return Some(Err(no_responders()));
        }
        Some(match leases.get_mut(&self.name) {
            Some((_, rev)) if *rev == self.rev => {
                *rev = self.bus.0.revision.fetch_add(1, Ordering::SeqCst) + 1;
                self.rev = *rev;
                self.bus.confirm(&self.name);
                Ok(())
            }
            _ => Err(BusError::LeaseLost {
                name: self.name.clone(),
            }),
        })
    }
}

impl LeaseApi for FakeLease {
    fn claim(&self) -> hgl_ai_bus::power::Claim {
        hgl_ai_bus::power::Claim {
            name: self.name.clone(),
            identity: 1,
            record: hgl_ai_proto::LockRecord {
                holder: self.holder.clone(),
                acquired_at: "now".into(),
                token: self.token.clone(),
            },
        }
    }
    async fn refresh(&mut self) -> Result<()> {
        let bus = self.bus.clone();
        let gate = g(&bus.0.refresh_pauses).get(&self.name).cloned();
        if let Some(pause) = gate {
            pause.wait().await;
        }
        loop {
            // Register before checking under the leases' guard.
            let resumed = bus.0.resumed.notified();
            if let Some(r) = self.refresh_once() {
                return r;
            }
            resumed.await;
        }
    }
    async fn release(self) -> Result<bool> {
        let mut leases = g(&self.bus.0.leases);
        if leases
            .get(&self.name)
            .is_some_and(|(_, rev)| *rev == self.rev)
        {
            leases.remove(&self.name);
            self.bus.0.changed.notify_waiters();
            return Ok(true);
        }
        Ok(false)
    }
}

pub struct FakeInbox {
    bus: FakeBus,
    seat: Seat,
}

impl InboxApi for FakeInbox {
    type Delivery = FakeDelivery;
    async fn fetch(&mut self, max: usize, wait: Duration) -> Result<Vec<FakeDelivery>> {
        let mut deadline = None;
        loop {
            assert!(
                !self.bus.0.inbox_broken.swap(false, Ordering::SeqCst),
                "the inbox broke"
            );
            let notified = self.bus.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut q = g(&self.bus.0.queues);
                let q = q.entry(self.seat.clone()).or_default();
                if !q.is_empty() {
                    let n = q.len().min(max);
                    self.bus.0.changed.notify_waiters();
                    return Ok(q
                        .drain(..n)
                        .map(
                            |(seq, delivered, subject, msg_id, note, stream)| FakeDelivery {
                                stream,
                                bus: self.bus.clone(),
                                seat: self.seat.clone(),
                                seq,
                                delivered,
                                subject,
                                msg_id,
                                note,
                            },
                        )
                        .collect());
                }
            }
            if wait.is_zero() {
                return Ok(Vec::new());
            }
            let expires = deadline.get_or_insert_with(|| self.bus.reply_after(wait));
            tokio::select! {
                _ = notified => {}
                _ = expires => return Ok(Vec::new()),
            }
        }
    }
}

pub struct FakeDelivery {
    stream: i128,
    bus: FakeBus,
    seat: Seat,
    seq: u64,
    delivered: u64,
    subject: String,
    msg_id: Option<String>,
    note: Note,
}

impl FakeDelivery {
    fn record(&self, e: Ev) {
        g(&self.bus.0.events).push((self.seq, e));
        self.bus.0.changed.notify_waiters();
        self.bus.0.watch.bump();
        self.bus.0.settled_notify.notify_waiters();
    }
}

impl DeliveryApi for FakeDelivery {
    fn stamp(&self) -> hgl_ai_bus::DeliveryStamp {
        hgl_ai_bus::DeliveryStamp {
            seq: self.seq,
            stream_created: self.stream,
        }
    }
    fn note(&self) -> &Note {
        &self.note
    }
    fn seq(&self) -> u64 {
        self.seq
    }
    fn delivered(&self) -> u64 {
        self.delivered
    }
    fn subject(&self) -> &str {
        &self.subject
    }
    fn msg_id(&self) -> Option<&str> {
        self.msg_id.as_deref()
    }
    async fn ack(&self) -> Result<()> {
        g(&self.bus.0.last_ack_attempt).insert(self.seq, self.delivered);
        self.bus.0.watch.bump();
        if let Some(n) = g(&self.bus.0.ack_failures)
            .get_mut(&self.seq)
            .filter(|n| **n > 0)
        {
            *n -= 1;
            return Err(BusError::Nats("ack failed".into()));
        }
        self.record(Ev::Ack);
        if g(&self.bus.0.lost_acks).remove(&self.seq) {
            return Err(BusError::Nats("ack confirmation lost".into()));
        }
        Ok(())
    }
    async fn nak(&self, delay: Duration) -> Result<()> {
        self.bus
            .record_shutdown(&self.seat, ShutdownEvent::Nak(self.seq));
        self.record(Ev::Nak(delay));
        if self.delivered < MAX_DELIVER {
            self.bus.schedule(
                delay,
                Scheduled::Redeliver(
                    self.seat.clone(),
                    Box::new((
                        self.seq,
                        self.delivered + 1,
                        self.subject.clone(),
                        self.msg_id.clone(),
                        self.note.clone(),
                        self.stream,
                    )),
                ),
            );
        }
        Ok(())
    }
    async fn term(&self) -> Result<()> {
        if let Some(n) = g(&self.bus.0.term_failures)
            .get_mut(&self.seq)
            .filter(|n| **n > 0)
        {
            *n -= 1;
            return Err(BusError::Nats("term failed".into()));
        }
        self.record(Ev::Term);
        if g(&self.bus.0.lost_terms).remove(&self.seq) {
            return Err(BusError::Nats("term confirmation lost".into()));
        }
        Ok(())
    }
    async fn in_progress(&self) -> Result<()> {
        let gate = g(&self.bus.0.progress).clone();
        if let Some(pause) = gate {
            pause.wait().await;
        }
        self.record(Ev::Progress);
        Ok(())
    }
}

/// A disk with a settable amount of free space.
/// Free space as set; `u64::MAX` is a failed reading.
pub struct FixedDisk(pub AtomicU64);

impl DiskProbe for FixedDisk {
    fn free_bytes(&self, _: &Path) -> std::io::Result<u64> {
        match self.0.load(Ordering::SeqCst) {
            u64::MAX => Err(std::io::Error::other("no reading")),
            b => Ok(b),
        }
    }
}
