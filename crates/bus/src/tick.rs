//! Reusable tick-subscription primitive (`design/components/scheduler.md`, hgl-ai#1396).
//!
//! Consumes [`EventKind::Tick`] (`hgl.events.tick` on `HGL_EVENTS`) in two explicit
//! delivery modes:
//!
//! 1. **Single-instance durable responder** ([`TickMode::Durable`] via
//!    [`Bus::events_feed`]): one instance processes each matching tick and acknowledges
//!    non-matching, stale, invalid, or duplicate events cleanly.
//! 2. **Broadcast / per-host sequence cursor** ([`TickMode::Sequence`] via
//!    [`Bus::event_next`]): every bridge/builder host reads host-wide ticks using the
//!    `Target::BySequence(STREAM_EVENTS)` grant without racing on a shared durable
//!    consumer, starting from the stream tail on cold start or an optional persisted cursor.
//!
//! Time and stream I/O sit behind [`TickClock`] and [`TickSource`] so downstream unit
//! tests run deterministically under scripted or virtual time (`#309`, `#1072`).

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_proto::timer::{Secs, TimerName};
use hgl_ai_proto::{Event, EventKind, ProtoError, TickEvent, parse_stamp};

use crate::{Bus, BusError, Feed, Result, StreamMsg};

const DEFAULT_DEDUP_CAPACITY: usize = 4096;

/// Clock seam for tick freshness evaluation (`now > TickEvent.not_after`).
pub trait TickClock: Send + Sync {
    /// Current Unix timestamp in UTC seconds.
    fn now_secs(&self) -> Secs;
}

/// Production wall clock backed by `chrono::Utc::now()`.
#[derive(Debug, Clone, Copy, Default)]
pub struct UtcClock;

impl TickClock for UtcClock {
    fn now_secs(&self) -> Secs {
        Utc::now().timestamp()
    }
}

/// Deterministic scripted clock for unit and integration tests.
#[derive(Debug, Clone)]
pub struct ScriptedClock {
    now: Arc<AtomicI64>,
}

impl ScriptedClock {
    pub fn new(now_secs: Secs) -> Self {
        Self {
            now: Arc::new(AtomicI64::new(now_secs)),
        }
    }

    pub fn set(&self, now_secs: Secs) {
        self.now.store(now_secs, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_secs: Secs) -> Secs {
        self.now.fetch_add(delta_secs, Ordering::SeqCst) + delta_secs
    }
}

impl TickClock for ScriptedClock {
    fn now_secs(&self) -> Secs {
        self.now.load(Ordering::SeqCst)
    }
}

/// Abstract stream message consumed by [`TickSubscriber`].
#[allow(async_fn_in_trait)]
pub trait TickMessage: Send {
    fn seq(&self) -> u64;
    fn subject(&self) -> &str;
    fn published_at(&self) -> DateTime<Utc>;
    fn payload(&self) -> &[u8];
    async fn ack(&self) -> Result<()>;
    async fn nak(&self, delay: Duration) -> Result<()>;
}

impl TickMessage for StreamMsg {
    fn seq(&self) -> u64 {
        self.seq
    }

    fn subject(&self) -> &str {
        &self.subject
    }

    fn published_at(&self) -> DateTime<Utc> {
        self.time
    }

    fn payload(&self) -> &[u8] {
        &self.payload
    }

    async fn ack(&self) -> Result<()> {
        StreamMsg::ack(self).await
    }

    async fn nak(&self, delay: Duration) -> Result<()> {
        StreamMsg::nak(self, delay).await
    }
}

/// Abstract event stream source behind [`TickSubscriber`].
#[allow(async_fn_in_trait)]
pub trait TickSource: Send {
    type Msg: TickMessage;

    /// True when messages come from a shared durable consumer requiring explicit ack/nak.
    fn is_durable(&self) -> bool;

    /// Current `HGL_EVENTS` stream sequence cursor in sequence mode (`None` in durable mode).
    fn cursor(&self) -> Option<u64>;

    /// Pull the next raw stream message (waiting up to `wait` in durable mode, or polling
    /// non-blockingly in sequence mode).
    async fn next_raw(&mut self, wait: Duration) -> Result<Option<Self::Msg>>;
}

/// Explicit delivery mode for [`TickSubscriber::open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickMode {
    /// Single-instance durable responder (`Bus::events_feed(responder)`).
    Durable { responder: String },
    /// Broadcast / per-host sequence cursor (`Bus::event_next("hgl.events.tick", seq)`).
    Sequence { cursor: Option<u64> },
}

/// Live NATS JetStream tick source backed by [`Bus`].
pub enum BusTickSource<'a> {
    Durable {
        feed: Box<Feed>,
    },
    Sequence {
        bus: &'a Bus,
        subject: String,
        cursor: u64,
    },
}

impl<'a> BusTickSource<'a> {
    pub async fn durable(bus: &'a Bus, responder: &str) -> Result<Self> {
        let feed = bus.events_feed(responder).await?;
        Ok(Self::Durable {
            feed: Box::new(feed),
        })
    }

    pub async fn sequence(bus: &'a Bus, initial_cursor: Option<u64>) -> Result<Self> {
        let cursor = match initial_cursor {
            Some(seq) => seq,
            None => bus.events_tail_seq().await?,
        };
        Ok(Self::Sequence {
            bus,
            subject: EventKind::Tick.subject(),
            cursor,
        })
    }
}

impl TickSource for BusTickSource<'_> {
    type Msg = StreamMsg;

    fn is_durable(&self) -> bool {
        matches!(self, Self::Durable { .. })
    }

    fn cursor(&self) -> Option<u64> {
        match self {
            Self::Durable { .. } => None,
            Self::Sequence { cursor, .. } => Some(*cursor),
        }
    }

    async fn next_raw(&mut self, wait: Duration) -> Result<Option<Self::Msg>> {
        match self {
            Self::Durable { feed } => feed.next(wait).await,
            Self::Sequence {
                bus,
                subject,
                cursor,
            } => {
                let msg = bus.event_next(subject, *cursor).await?;
                if let Some(m) = &msg {
                    *cursor = m.seq;
                }
                Ok(msg)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DedupKey {
    event_id: String,
    schedule: String,
    registration: Option<String>,
    seq: u64,
}

impl DedupKey {
    fn new(event_id: &str, schedule: &str, seq: u64) -> Self {
        Self {
            event_id: event_id.to_string(),
            schedule: schedule.to_string(),
            registration: tick_registration_tag(event_id, seq),
            seq,
        }
    }
}

/// Extract the `(created, generation)` registration tag from a scheduler-generated
/// `tick-<name>-<created>-g<gen>-<seq>` id so recreating a schedule under the same
/// name (which resets `seq` to 1 with a strictly higher `generation`) is never
/// treated as a duplicate of the retired registration's `seq`.
fn tick_registration_tag(event_id: &str, seq: u64) -> Option<String> {
    if !event_id.starts_with("tick-") {
        return None;
    }
    let suffix = format!("-{seq}");
    let prefix = event_id.strip_suffix(&suffix)?;
    let (_, gen_digits) = prefix.rsplit_once("-g")?;
    if !gen_digits.is_empty() && gen_digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(prefix.to_string())
    } else {
        None
    }
}

#[derive(Debug)]
struct DedupState {
    capacity: usize,
    ids: HashSet<String>,
    id_order: VecDeque<String>,
    seqs: HashSet<(String, Option<String>, u64)>,
    seq_order: VecDeque<(String, Option<String>, u64)>,
}

impl DedupState {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            ids: HashSet::new(),
            id_order: VecDeque::new(),
            seqs: HashSet::new(),
            seq_order: VecDeque::new(),
        }
    }

    fn is_duplicate(&self, key: &DedupKey) -> bool {
        self.ids.contains(&key.event_id)
            || self
                .seqs
                .contains(&(key.schedule.clone(), key.registration.clone(), key.seq))
    }

    fn mark_seen(&mut self, key: DedupKey) {
        if self.ids.insert(key.event_id.clone()) {
            self.id_order.push_back(key.event_id);
            while self.id_order.len() > self.capacity {
                if let Some(old) = self.id_order.pop_front() {
                    self.ids.remove(&old);
                }
            }
        }
        let seq_key = (key.schedule, key.registration, key.seq);
        if self.seqs.insert(seq_key.clone()) {
            self.seq_order.push_back(seq_key);
            while self.seq_order.len() > self.capacity {
                if let Some(old) = self.seq_order.pop_front() {
                    self.seqs.remove(&old);
                }
            }
        }
    }
}

/// A validated, fresh, deduplicated tick delivered by [`TickSubscriber`].
pub struct TickDelivery<M = StreamMsg> {
    event: Event,
    tick: TickEvent,
    stream_seq: u64,
    published_at: DateTime<Utc>,
    due_secs: Secs,
    not_after_secs: Secs,
    msg: Option<M>,
    dedup: Option<Arc<Mutex<DedupState>>>,
    dedup_key: Option<DedupKey>,
}

impl<M: TickMessage> TickDelivery<M> {
    pub fn event(&self) -> &Event {
        &self.event
    }

    pub fn tick(&self) -> &TickEvent {
        &self.tick
    }

    pub fn schedule(&self) -> &str {
        &self.tick.schedule
    }

    pub fn seq(&self) -> u64 {
        self.tick.seq
    }

    pub fn stream_seq(&self) -> u64 {
        self.stream_seq
    }

    pub fn event_id(&self) -> &str {
        &self.event.id
    }

    pub fn is_manual(&self) -> bool {
        self.tick.manual
    }

    pub fn due_secs(&self) -> Secs {
        self.due_secs
    }

    pub fn not_after_secs(&self) -> Secs {
        self.not_after_secs
    }

    pub fn published_at(&self) -> DateTime<Utc> {
        self.published_at
    }

    /// Acknowledge processing in durable mode and record this tick as seen for
    /// deduplication. In sequence-cursor mode, deduplication is already recorded on
    /// delivery and this is a no-op.
    pub async fn ack(&self) -> Result<()> {
        if let Some(msg) = &self.msg {
            msg.ack().await?;
        }
        if let (Some(dedup), Some(key)) = (&self.dedup, &self.dedup_key) {
            dedup
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mark_seen(key.clone());
        }
        Ok(())
    }

    /// Request redelivery after `delay` in durable mode without marking the tick as
    /// seen, so the retried delivery will be presented again while still fresh.
    pub async fn nak(&self, delay: Duration) -> Result<()> {
        if let Some(msg) = &self.msg {
            msg.nak(delay).await?;
        }
        Ok(())
    }
}

/// Reusable subscriber for `EventKind::Tick` events on `HGL_EVENTS`.
pub struct TickSubscriber<S, C = UtcClock> {
    source: S,
    clock: C,
    schedules: BTreeSet<String>,
    tick_subject: String,
    dedup: Arc<Mutex<DedupState>>,
}

impl<'a> TickSubscriber<BusTickSource<'a>, UtcClock> {
    /// Open a subscriber in the requested [`TickMode`], filtering to `schedules`.
    pub async fn open<I, T>(bus: &'a Bus, mode: TickMode, schedules: I) -> Result<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        let source = match mode {
            TickMode::Durable { responder } => BusTickSource::durable(bus, &responder).await?,
            TickMode::Sequence { cursor } => BusTickSource::sequence(bus, cursor).await?,
        };
        Self::with_parts(source, UtcClock, schedules)
    }

    /// Open a single-instance durable responder subscriber via `Bus::events_feed(responder)`.
    pub async fn durable<I, T>(bus: &'a Bus, responder: &str, schedules: I) -> Result<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        Self::open(
            bus,
            TickMode::Durable {
                responder: responder.to_string(),
            },
            schedules,
        )
        .await
    }

    /// Open a broadcast / per-host sequence-cursor subscriber via `Bus::event_next`.
    /// Starts from the `HGL_EVENTS` stream tail when `cursor` is `None`, or strictly
    /// after `seq` when `Some(seq)`.
    pub async fn sequence<I, T>(bus: &'a Bus, schedules: I, cursor: Option<u64>) -> Result<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        Self::open(bus, TickMode::Sequence { cursor }, schedules).await
    }
}

impl<S, C> TickSubscriber<S, C>
where
    S: TickSource,
    C: TickClock,
{
    /// Construct a [`TickSubscriber`] from an arbitrary [`TickSource`] and [`TickClock`].
    pub fn with_parts<I, T>(source: S, clock: C, schedules: I) -> Result<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        let mut set = BTreeSet::new();
        for item in schedules {
            let name = TimerName::new(item.into())?;
            set.insert(name.into());
        }
        if set.is_empty() {
            return Err(BusError::Proto(ProtoError::Note(
                "tick subscriber requires at least one schedule name".into(),
            )));
        }
        Ok(Self {
            source,
            clock,
            schedules: set,
            tick_subject: EventKind::Tick.subject(),
            dedup: Arc::new(Mutex::new(DedupState::new(DEFAULT_DEDUP_CAPACITY))),
        })
    }

    /// Replace the clock implementation (for scripted/virtual time tests).
    pub fn with_clock<C2: TickClock>(self, clock: C2) -> TickSubscriber<S, C2> {
        TickSubscriber {
            source: self.source,
            clock,
            schedules: self.schedules,
            tick_subject: self.tick_subject,
            dedup: self.dedup,
        }
    }

    /// Override the bounded in-memory deduplication window size.
    pub fn with_dedup_capacity(self, capacity: usize) -> Self {
        *self.dedup.lock().unwrap_or_else(|e| e.into_inner()) = DedupState::new(capacity);
        self
    }

    pub fn schedules(&self) -> &BTreeSet<String> {
        &self.schedules
    }

    pub fn is_durable(&self) -> bool {
        self.source.is_durable()
    }

    pub fn cursor(&self) -> Option<u64> {
        self.source.cursor()
    }

    /// Receive the next matching, fresh, non-duplicate tick using the subscriber's clock.
    pub async fn next(&mut self, wait: Duration) -> Result<Option<TickDelivery<S::Msg>>> {
        let now = self.clock.now_secs();
        self.next_at(wait, now).await
    }

    /// Receive the next matching, fresh, non-duplicate tick evaluated at instant `now`.
    /// Non-matching, stale (`now > not_after`), invalid, and duplicate messages are skipped
    /// (and acknowledged cleanly in durable mode).
    pub async fn next_at(
        &mut self,
        wait: Duration,
        now: Secs,
    ) -> Result<Option<TickDelivery<S::Msg>>> {
        loop {
            let Some(msg) = self.source.next_raw(wait).await? else {
                return Ok(None);
            };
            if let Some(evaluated) = self.evaluate(&msg, now) {
                let stream_seq = msg.seq();
                let published_at = msg.published_at();
                if self.source.is_durable() {
                    return Ok(Some(TickDelivery {
                        event: evaluated.event,
                        tick: evaluated.tick,
                        stream_seq,
                        published_at,
                        due_secs: evaluated.due_secs,
                        not_after_secs: evaluated.not_after_secs,
                        msg: Some(msg),
                        dedup: Some(self.dedup.clone()),
                        dedup_key: Some(evaluated.dedup_key),
                    }));
                }
                self.dedup
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .mark_seen(evaluated.dedup_key);
                return Ok(Some(TickDelivery {
                    event: evaluated.event,
                    tick: evaluated.tick,
                    stream_seq,
                    published_at,
                    due_secs: evaluated.due_secs,
                    not_after_secs: evaluated.not_after_secs,
                    msg: None,
                    dedup: None,
                    dedup_key: None,
                }));
            }
            if self.source.is_durable() {
                msg.ack().await?;
            }
        }
    }

    fn evaluate(&self, msg: &S::Msg, now: Secs) -> Option<EvaluatedTick> {
        if msg.subject() != self.tick_subject {
            return None;
        }
        let event: Event = match serde_json::from_slice(msg.payload()) {
            Ok(ev) => ev,
            Err(e) => {
                tracing::warn!(seq = msg.seq(), "ignoring malformed tick event JSON: {e}");
                return None;
            }
        };
        if let Err(e) = event.check() {
            tracing::warn!(seq = msg.seq(), id = %event.id, "ignoring invalid tick event: {e}");
            return None;
        }
        if event.kind != EventKind::Tick {
            return None;
        }
        let tick = event.tick.clone()?;
        if !self.schedules.contains(&tick.schedule) {
            return None;
        }
        let (due_dt, not_after_dt) = (parse_stamp(&tick.due)?, parse_stamp(&tick.not_after)?);
        let due_secs = due_dt.timestamp();
        let not_after_secs = not_after_dt.timestamp();
        if now > not_after_secs {
            tracing::debug!(
                seq = msg.seq(),
                schedule = %tick.schedule,
                tick_seq = tick.seq,
                now,
                not_after = not_after_secs,
                "dropping stale tick past not_after"
            );
            return None;
        }
        let dedup_key = DedupKey::new(&event.id, &tick.schedule, tick.seq);
        if self
            .dedup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_duplicate(&dedup_key)
        {
            tracing::debug!(
                seq = msg.seq(),
                id = %event.id,
                schedule = %tick.schedule,
                tick_seq = tick.seq,
                "dropping duplicate tick"
            );
            return None;
        }
        Some(EvaluatedTick {
            event,
            tick,
            due_secs,
            not_after_secs,
            dedup_key,
        })
    }
}

struct EvaluatedTick {
    event: Event,
    tick: TickEvent,
    due_secs: Secs,
    not_after_secs: Secs,
    dedup_key: DedupKey,
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use hgl_ai_proto::timer::{secs_to_stamp, tick_event_id};
    use hgl_ai_proto::{EVENT_VERSION, TickEvent};

    use super::*;

    #[derive(Clone)]
    struct FakeMsg {
        seq: u64,
        subject: String,
        payload: Vec<u8>,
        acked: Arc<AtomicBool>,
        nak_count: Arc<AtomicUsize>,
    }

    impl FakeMsg {
        fn new(seq: u64, subject: &str, payload: Vec<u8>) -> Self {
            Self {
                seq,
                subject: subject.to_string(),
                payload,
                acked: Arc::new(AtomicBool::new(false)),
                nak_count: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl TickMessage for FakeMsg {
        fn seq(&self) -> u64 {
            self.seq
        }

        fn subject(&self) -> &str {
            &self.subject
        }

        fn published_at(&self) -> DateTime<Utc> {
            DateTime::UNIX_EPOCH
        }

        fn payload(&self) -> &[u8] {
            &self.payload
        }

        async fn ack(&self) -> Result<()> {
            self.acked.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn nak(&self, _delay: Duration) -> Result<()> {
            self.nak_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct FakeDurableSource {
        queue: VecDeque<FakeMsg>,
    }

    impl FakeDurableSource {
        fn new(msgs: Vec<FakeMsg>) -> Self {
            Self {
                queue: msgs.into_iter().collect(),
            }
        }

        fn push(&mut self, msg: FakeMsg) {
            self.queue.push_back(msg);
        }
    }

    impl TickSource for FakeDurableSource {
        type Msg = FakeMsg;

        fn is_durable(&self) -> bool {
            true
        }

        fn cursor(&self) -> Option<u64> {
            None
        }

        async fn next_raw(&mut self, _wait: Duration) -> Result<Option<Self::Msg>> {
            Ok(self.queue.pop_front())
        }
    }

    #[derive(Clone)]
    struct FakeStreamLog {
        messages: Arc<Mutex<Vec<FakeMsg>>>,
    }

    impl FakeStreamLog {
        fn new(initial: Vec<FakeMsg>) -> Self {
            Self {
                messages: Arc::new(Mutex::new(initial)),
            }
        }

        fn append(&self, msg: FakeMsg) {
            self.messages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(msg);
        }

        fn tail_seq(&self) -> u64 {
            self.messages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last()
                .map(|m| m.seq)
                .unwrap_or(0)
        }
    }

    struct FakeSequenceSource {
        log: FakeStreamLog,
        cursor: u64,
        subject: String,
    }

    impl FakeSequenceSource {
        fn open(log: FakeStreamLog, initial_cursor: Option<u64>) -> Self {
            let cursor = initial_cursor.unwrap_or_else(|| log.tail_seq());
            Self {
                log,
                cursor,
                subject: EventKind::Tick.subject(),
            }
        }
    }

    impl TickSource for FakeSequenceSource {
        type Msg = FakeMsg;

        fn is_durable(&self) -> bool {
            false
        }

        fn cursor(&self) -> Option<u64> {
            Some(self.cursor)
        }

        async fn next_raw(&mut self, _wait: Duration) -> Result<Option<Self::Msg>> {
            let guard = self.log.messages.lock().unwrap_or_else(|e| e.into_inner());
            let found = guard
                .iter()
                .find(|m| m.seq > self.cursor && m.subject == self.subject)
                .cloned();
            if let Some(ref m) = found {
                self.cursor = m.seq;
            }
            Ok(found)
        }
    }

    fn tick_msg(
        stream_seq: u64,
        id: &str,
        schedule: &str,
        seq: u64,
        due: Secs,
        not_after: Secs,
        manual: bool,
    ) -> FakeMsg {
        let ev = Event {
            v: EVENT_VERSION,
            id: id.to_string(),
            at: secs_to_stamp(due),
            by: "scheduler".into(),
            kind: EventKind::Tick,
            repo: None,
            commit: None,
            pr: None,
            merge: None,
            forge: None,
            task: None,
            note: None,
            turn: None,
            ending: None,
            progress: None,
            retry: None,
            tick: Some(TickEvent {
                schedule: schedule.to_string(),
                seq,
                due: secs_to_stamp(due),
                not_after: secs_to_stamp(not_after),
                manual,
            }),
            usage: None,
            refusal: None,
        };
        FakeMsg::new(
            stream_seq,
            &EventKind::Tick.subject(),
            serde_json::to_vec(&ev).unwrap(),
        )
    }

    fn non_tick_msg(stream_seq: u64, id: &str) -> FakeMsg {
        let ev = Event::new(
            id.to_string(),
            secs_to_stamp(100),
            "coord".into(),
            EventKind::Stall,
        );
        FakeMsg::new(
            stream_seq,
            &EventKind::Stall.subject(),
            serde_json::to_vec(&ev).unwrap(),
        )
    }

    #[tokio::test]
    async fn validates_schedule_names_and_rejects_empty() {
        let src = FakeDurableSource::new(Vec::new());
        let clock = ScriptedClock::new(100);
        assert!(
            TickSubscriber::with_parts(src, clock.clone(), Vec::<String>::new()).is_err(),
            "empty schedule list must be rejected"
        );
        let src = FakeDurableSource::new(Vec::new());
        assert!(
            TickSubscriber::with_parts(src, clock, ["InvalidName"]).is_err(),
            "invalid schedule name must be rejected"
        );
    }

    #[tokio::test]
    async fn durable_filters_drops_stale_preserves_manual_and_acks_skipped() {
        let non_tick = non_tick_msg(1, "stall-1");
        let other_sched = tick_msg(2, "tick-other-1", "forge-backup", 1, 100, 300, false);
        let stale = tick_msg(3, "tick-stale-1", "precheck-harvest", 1, 100, 199, false);
        let boundary_fresh = tick_msg(4, "tick-bound-2", "precheck-harvest", 2, 100, 200, false);
        let manual_fresh = tick_msg(5, "tick-manual-3", "precheck-harvest", 3, 200, 320, true);
        let malformed = FakeMsg::new(6, &EventKind::Tick.subject(), b"{not-json".to_vec());

        let tracked = vec![
            non_tick.clone(),
            other_sched.clone(),
            stale.clone(),
            boundary_fresh.clone(),
            manual_fresh.clone(),
            malformed.clone(),
        ];
        let src = FakeDurableSource::new(tracked.clone());
        let clock = ScriptedClock::new(200);
        let mut sub = TickSubscriber::with_parts(src, clock.clone(), ["precheck-harvest"]).unwrap();
        assert!(sub.is_durable());
        assert_eq!(sub.cursor(), None);

        // First delivered tick: `boundary_fresh` (now == not_after == 200 is fresh).
        // Prior non-tick, non-matching schedule, and stale (`200 > 199`) were skipped & acked.
        let d1 = sub.next(Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(d1.stream_seq(), 4);
        assert_eq!(d1.schedule(), "precheck-harvest");
        assert_eq!(d1.seq(), 2);
        assert!(!d1.is_manual());
        assert_eq!(d1.due_secs(), 100);
        assert_eq!(d1.not_after_secs(), 200);
        assert!(tracked[0].acked.load(Ordering::SeqCst));
        assert!(tracked[1].acked.load(Ordering::SeqCst));
        assert!(tracked[2].acked.load(Ordering::SeqCst));
        assert!(!tracked[3].acked.load(Ordering::SeqCst));
        d1.ack().await.unwrap();
        assert!(tracked[3].acked.load(Ordering::SeqCst));

        // Second delivered tick: fresh manual trigger (`manual: true`).
        let d2 = sub.next(Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(d2.stream_seq(), 5);
        assert_eq!(d2.seq(), 3);
        assert!(d2.is_manual());
        d2.ack().await.unwrap();
        assert!(tracked[4].acked.load(Ordering::SeqCst));

        // Malformed message at seq 6 is skipped and acked cleanly; stream ends with None.
        assert!(sub.next(Duration::from_secs(1)).await.unwrap().is_none());
        assert!(tracked[5].acked.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn deduplicates_repeated_deliveries_but_preserves_nak_redelivery_and_recreated_schedules()
    {
        let name = TimerName::new("usage-poll").unwrap();
        let id_g1_s1 = tick_event_id(&name, 999, 1, 1);
        let id_g2_s1 = tick_event_id(&name, 999, 2, 1);

        let m1 = tick_msg(1, &id_g1_s1, "usage-poll", 1, 100, 500, false);
        // Same event id replayed at another stream seq
        let m1_dup_id = tick_msg(2, &id_g1_s1, "usage-poll", 1, 100, 500, false);
        // Synthetic different id with same (schedule, seq) as a synthetic tick
        let synth1 = tick_msg(3, "synth-1", "usage-poll", 10, 110, 500, false);
        let synth1_dup_seq = tick_msg(4, "synth-2", "usage-poll", 10, 110, 500, false);
        // Recreated schedule under new generation resets seq to 1 -> NOT a duplicate!
        let m_recreated = tick_msg(5, &id_g2_s1, "usage-poll", 1, 120, 500, false);

        let src = FakeDurableSource::new(vec![m1.clone()]);
        let clock = ScriptedClock::new(150);
        let mut sub = TickSubscriber::with_parts(src, clock, ["usage-poll"]).unwrap();

        // First pull nak'd -> redelivery is NOT dropped as duplicate.
        let first = sub.next(Duration::from_secs(1)).await.unwrap().unwrap();
        first.nak(Duration::from_secs(5)).await.unwrap();
        assert_eq!(m1.nak_count.load(Ordering::SeqCst), 1);

        // Push redelivery + duplicates + recreated generation.
        sub.source.push(m1.clone());
        sub.source.push(m1_dup_id.clone());
        sub.source.push(synth1.clone());
        sub.source.push(synth1_dup_seq.clone());
        sub.source.push(m_recreated.clone());

        let redelivered = sub.next(Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(redelivered.event_id(), id_g1_s1);
        redelivered.ack().await.unwrap();

        // `m1_dup_id` (seq 2) is dropped & auto-acked; next delivered is `synth1` (seq 3).
        let d_synth = sub.next(Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(d_synth.stream_seq(), 3);
        assert!(m1_dup_id.acked.load(Ordering::SeqCst));
        d_synth.ack().await.unwrap();

        // `synth1_dup_seq` (seq 4) is dropped & auto-acked; next delivered is `m_recreated` (seq 5).
        let d_recreated = sub.next(Duration::from_secs(1)).await.unwrap().unwrap();
        assert_eq!(d_recreated.stream_seq(), 5);
        assert_eq!(d_recreated.event_id(), id_g2_s1);
        assert!(synth1_dup_seq.acked.load(Ordering::SeqCst));
        d_recreated.ack().await.unwrap();

        assert!(sub.next(Duration::from_secs(1)).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sequence_cursor_starts_at_tail_filters_and_advances_across_restarts() {
        let log = FakeStreamLog::new(vec![
            non_tick_msg(1, "old-stall"),
            tick_msg(2, "old-tick", "bridge-report", 1, 50, 200, false),
        ]);
        let clock = ScriptedClock::new(100);

        // Cold start (`None`): begins from stream tail (seq 2), so seq 2 is not replayed.
        let mut sub1 = TickSubscriber::with_parts(
            FakeSequenceSource::open(log.clone(), None),
            clock.clone(),
            ["bridge-report", "bridge-clean"],
        )
        .unwrap();
        assert!(!sub1.is_durable());
        assert_eq!(sub1.cursor(), Some(2));
        assert!(sub1.next(Duration::ZERO).await.unwrap().is_none());

        // Publish unrelated schedule, stale tick, and two matching fresh ticks.
        log.append(tick_msg(3, "other", "forge-backup", 1, 100, 300, false));
        log.append(tick_msg(4, "stale", "bridge-clean", 1, 50, 99, false));
        log.append(tick_msg(5, "rep-1", "bridge-report", 2, 100, 300, false));
        log.append(tick_msg(6, "cln-man", "bridge-clean", 2, 105, 300, true));

        let d1 = sub1.next(Duration::ZERO).await.unwrap().unwrap();
        assert_eq!(d1.stream_seq(), 5);
        assert_eq!(d1.schedule(), "bridge-report");
        assert_eq!(sub1.cursor(), Some(5));
        d1.ack().await.unwrap();

        // Persist cursor = 5, simulate host restart while seq 6 and seq 7 arrive.
        let saved_cursor = sub1.cursor().unwrap();
        drop(sub1);
        log.append(tick_msg(7, "cln-3", "bridge-clean", 3, 110, 300, false));

        let mut sub2 = TickSubscriber::with_parts(
            FakeSequenceSource::open(log.clone(), Some(saved_cursor)),
            clock,
            ["bridge-report", "bridge-clean"],
        )
        .unwrap();
        let d2 = sub2.next(Duration::ZERO).await.unwrap().unwrap();
        assert_eq!(d2.stream_seq(), 6);
        assert_eq!(d2.schedule(), "bridge-clean");
        assert!(d2.is_manual());

        let d3 = sub2.next(Duration::ZERO).await.unwrap().unwrap();
        assert_eq!(d3.stream_seq(), 7);
        assert_eq!(d3.schedule(), "bridge-clean");
        assert!(!d3.is_manual());
        assert_eq!(sub2.cursor(), Some(7));
        assert!(sub2.next(Duration::ZERO).await.unwrap().is_none());
    }
}
