//! How far the first read of the history is, for health, and the gate that
//! keeps the events and the unit's `up` back until it ends. Requests are
//! answered meanwhile.
use crate::{HostVersion, Projector, late, policy::Policy, saved::Fold, usual::Shown};
use async_trait::async_trait;
use chrono::Duration;
use futures::{StreamExt, stream};
use hgl_ai_kit::{
    Answer, Check, Clock, Deliveries, Doc, Draft, EventStep, Hub, Message, NoteInbox, Place,
    Revision, Revisions, Seat, SendReceipt, StreamState, Time, hub::EVENTS, hub::Result,
};
use serde_json::Value;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// The check of `health.v1` that says how far the reading is.
const CHECK: &str = "picture";

/// How far the counted step in work is, and since when.
struct Far {
    what: String,
    done: usize,
    total: usize,
    /// The step at two times, a minute or more apart once it has run that long. The rate
    /// counts from the first, so it is that of the last one to two minutes.
    marks: [(Time, usize); 2],
}
impl Far {
    fn told(&self, now: Time) -> String {
        let (since, before) = self.marks[0];
        let left = self.total.saturating_sub(self.done);
        let seconds = (now - since).as_seconds_f64();
        let mut told = format!("{} of {} {}, {left} left", self.done, self.total, self.what);
        if seconds >= 1.0 {
            let rate = (self.done - before) as f64 / seconds;
            told += &format!(", {rate:.1} a second");
            if rate > 0.0 {
                let minutes = (left as f64 / rate / 60.0).ceil();
                told += &format!(", {minutes} min to go at that");
            }
        }
        told
    }
}

#[derive(Default)]
struct Now {
    /// No event and no way is taken now.
    busy: bool,
    starting: bool,
    standby: bool,
    /// Why the whole history is folded again, and for which event.
    whole: Option<String>,
    step: String,
    /// How the reading began: from a saved picture or not.
    from: String,
    unsaved: Option<String>,
    rules_problem: Option<String>,
    invalid_rules: bool,
    /// The place of the entry for which no picture is saved.
    unsettled: Option<u64>,
    /// The history is read beside the writer.
    beside: bool,
    /// The pace of the last rules that were read, which a round in work takes too.
    pace: Option<BesideReads>,
    /// That of the service, from its start on.
    clock: Option<Arc<dyn Clock>>,
    /// Of the round beside the writer that is in work.
    far: Option<Far>,
    /// When the next entry's turn is. It outlasts a round, so that short ones do not
    /// each begin with a read at once.
    turn: Option<Time>,
}

impl Now {
    fn count(&mut self, what: &str, done: usize, total: usize) {
        self.step = format!("{done} of {total} {what}");
        let Some(clock) = self.clock.as_ref().filter(|_| self.beside) else {
            return;
        };
        let mark = (clock.now(), done);
        match &mut self.far {
            Some(far) if far.what == what && far.done <= done => {
                (far.done, far.total) = (done, total);
                if mark.0 - far.marks[1].0 >= Duration::minutes(1) {
                    far.marks = [far.marks[1], mark];
                }
            }
            far => {
                *far = Some(Far {
                    what: what.into(),
                    done,
                    total,
                    marks: [mark; 2],
                });
            }
        }
    }
    /// With the real rate beside the one allowed, so that a slow hub shows (hgl-ai#8079).
    fn standby_told(&self) -> String {
        let mut told = "standby: reading".to_owned();
        if let (Some(far), Some(clock)) = (&self.far, &self.clock) {
            told += &format!(", {}", far.told(clock.now()));
            if let Some(pace) = self.pace {
                told += &format!("; beside_reads_per_second is {}", pace.0);
            }
        }
        told
    }
}

/// How many entries of the index a second a reading beside the writer takes at most:
/// `beside_reads_per_second`. The writer works on the same hub meanwhile.
/// The default is below the 1,250 a second of an unpaced full read of 1.54 million entries,
/// fold and save included, on a copy of the hub with no writer beside it (hgl-ai#7968).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BesideReads(u32);
impl Default for BesideReads {
    fn default() -> Self {
        Self(1_000)
    }
}
impl BesideReads {
    const MOST: u32 = 10_000;
    pub fn new(reads: i64) -> anyhow::Result<Self> {
        let known = u32::try_from(reads).ok();
        let good = known.filter(|n| (1..=Self::MOST).contains(n)).map(Self);
        good.ok_or_else(|| {
            anyhow::anyhow!(
                "beside_reads_per_second is {reads}, and not from 1 to {}",
                Self::MOST
            )
        })
    }
    pub(super) fn per_second(self) -> u64 {
        self.0.into()
    }
    fn gap(self) -> Duration {
        Duration::nanoseconds(1_000_000_000 / i64::from(self.0))
    }
}

#[derive(Clone, Default)]
pub(super) struct Reading {
    now: Arc<Mutex<Now>>,
    /// A setting, and no progress: it is here since every fold has the reading.
    pub policy: Policy,
    /// Another setting: whose saved picture is read and written.
    pub fold: Fold,
    /// Another: the version of each `doc.state.host`.
    pub hosts: HostVersion,
    /// None: as fast as the hub gives them.
    pub beside_reads: Option<BesideReads>,
}

impl Reading {
    pub fn showing(shown: Shown) -> Self {
        Self {
            policy: Policy {
                shown,
                ..Policy::default()
            },
            ..Self::default()
        }
    }
    /// The same settings for the read of a rebuild, which health does not show.
    pub fn quiet(&self) -> Self {
        Self {
            policy: self.policy,
            hosts: self.hosts,
            ..Self::default()
        }
    }
    pub fn of(fold: Fold) -> Self {
        Self {
            fold,
            ..Self::default()
        }
    }
    /// The entries are read beside the writer, at the pace of the setting. Until the drop.
    pub fn beside(&self) -> Beside<'_> {
        let mut now = self.now();
        (now.beside, now.far) = (true, None);
        drop(now);
        Beside(self)
    }
    /// Wait until the next entry of the index may be read. The turn is taken only as it
    /// comes, so a wait that is dropped, or that ends late, leaves none behind.
    pub async fn turn(&self, clock: &dyn Clock) {
        let Some(first) = self.beside_reads else {
            return;
        };
        loop {
            let at = {
                let mut now = self.now();
                if !now.beside {
                    return;
                }
                let time = clock.now();
                let at = now.turn.map_or(time, |next| {
                    next.max(time - Duration::milliseconds(self.policy.lag_ms))
                });
                if at <= time {
                    now.turn = Some(at + now.pace.unwrap_or(first).gap());
                    return;
                }
                at
            };
            clock.until(at).await;
        }
    }
    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn begin(&self, clock: Arc<dyn Clock>, standby: bool) {
        let mut now = self.now();
        now.clock = Some(clock);
        now.standby = standby;
        now.busy = true;
        now.starting = true;
        now.step = "the index is listed".into();
    }
    pub fn end(&self) {
        let mut now = self.now();
        now.busy = false;
        now.starting = false;
        now.standby = false;
        now.whole = None;
    }
    /// An event is handled while the service still answers. It holds the
    /// picture, so a way that waited for it would never end. Until the drop.
    pub fn hold(&self) -> Hold<'_> {
        self.now().busy = true;
        Hold(self)
    }
    /// The whole history is folded again, for `cause` if an event is why.
    pub fn whole(&self, why: &str, cause: Option<&Message>) {
        let cause = cause.map_or_else(|| "the start".into(), late::named);
        tracing::warn!(%cause, %why, "folds the whole history again");
        let mut now = self.now();
        now.whole = Some(format!("for {cause}: {why}"));
        now.from.clear();
        now.step = "the index is listed".into();
    }
    pub fn folded(&self) {
        self.now().whole = None;
    }
    pub fn pace(&self, pace: BesideReads) {
        self.now().pace = Some(pace);
    }
    pub fn progress(&self) -> String {
        self.now().step.clone()
    }
    pub fn busy(&self) -> bool {
        self.now().busy
    }
    pub fn began(&self, from: String) {
        self.now().from = from;
    }
    pub fn rules_problem(&self, problem: Option<String>) {
        self.now().rules_problem = problem;
    }
    pub fn invalid_rules(&self, invalid: bool) {
        self.now().invalid_rules = invalid;
    }
    pub fn saved(&self, failed: Option<String>) {
        self.now().unsaved = failed;
    }
    pub fn unsettled(&self, place: Option<u64>) {
        self.now().unsettled = place;
    }
    /// `done` of `total` are done. The fold itself waits for nothing, so this
    /// also lets the service answer.
    pub async fn step(&self, what: &str, done: usize, total: usize) {
        self.now().count(what, done, total);
        if done % self.policy.turn == self.policy.turn - 1 {
            tokio::task::yield_now().await;
        }
    }
    pub fn checks(&self) -> Vec<Check> {
        let now = self.now();
        let wait = "wait while this changes; if it stays the same, read the log";
        let whole = now.whole.as_ref();
        let why = whole.map(|w| format!("; all of it, {w}"));
        let far = format!(
            "reads its history{}: {}{}",
            now.from,
            now.step,
            why.unwrap_or_default()
        );
        let mut checks = vec![if now.standby {
            Check::ok(CHECK, now.standby_told())
        } else if now.starting {
            // Deploy asks once it has the `up`, which comes after this.
            Check::fail(CHECK, far, wait)
        } else if whole.is_some() {
            // The documents stay as they were before the event.
            Check::warn(CHECK, far, wait)
        } else {
            Check::ok(CHECK, format!("history read{}", now.from))
        }];
        if let Some(why) = &now.rules_problem {
            checks.push(Check::warn(
                "operating rules",
                format!("keeping previous values: {why}"),
                "check the state section of the rules and hub access",
            ));
        }
        if now.invalid_rules {
            checks.push(Check::warn(
                "timeline retention",
                "invalid rules document, timeline removal is suspended",
                "correct the rules or use `hgl-ai rules revert N --reason TEXT`",
            ));
        }
        if let Some(why) = &now.unsaved {
            checks.push(Check::warn(
                "saved picture",
                format!("not saved, so the next start reads more: {why}"),
                "do what the message asks, or mend what the hub refuses; it is tried again as \
                 events come",
            ));
        }
        if let Some(place) = now.unsettled {
            checks.push(Check::warn(
                "saved picture",
                format!(
                    "not saved, so the next start reads more: the event at EVT place \
                     {place} is not finished"
                ),
                "it is tried again when it comes again; one that state cannot get past is set \
                 aside with `hgl-ai state override skip ID --reason TEXT`",
            ));
        }
        checks
    }
}

pub(super) struct Hold<'a>(&'a Reading);
impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

pub(super) struct Beside<'a>(&'a Reading);
impl Drop for Beside<'_> {
    fn drop(&mut self) {
        let mut now = self.0.now();
        (now.beside, now.far) = (false, None);
        now.whole = None;
    }
}

const UP: &str = "evt.state.up";

/// What opens the hub of [`gate`].
pub(super) struct Gate {
    open: watch::Sender<bool>,
    up: Arc<Mutex<Option<Draft>>>,
}
impl Gate {
    /// Publish the `up` that was kept back, and let the events begin.
    pub async fn open(&self, hub: &dyn Hub) -> Result<()> {
        let up = self
            .up
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(up) = up {
            hub.publish(up).await?;
        }
        self.open.send_replace(true);
        Ok(())
    }
}

/// Events wait for the gate. Only a cold start holds back its `up` too.
///
/// An event that needs more than one fold is handled by `projector` as it comes, so
/// that the service answers its health meanwhile.
pub(super) fn gate(hub: Arc<dyn Hub>, projector: Projector, standby: bool) -> (Arc<dyn Hub>, Gate) {
    let (open, live) = watch::channel(false);
    let up = Arc::default();
    let gate = Gate {
        open,
        up: Arc::clone(&up),
    };
    let gated = Gated {
        hub,
        live,
        up,
        projector,
        standby,
    };
    (Arc::new(gated), gate)
}

struct Gated {
    hub: Arc<dyn Hub>,
    live: watch::Receiver<bool>,
    up: Arc<Mutex<Option<Draft>>>,
    projector: Projector,
    standby: bool,
}

#[async_trait]
impl Hub for Gated {
    /// On a cold start, open now so that a consumer failure comes before
    /// `up`. Its deliveries are first polled once the gate is open: the hub gives
    /// one only to a reader that asks, so none waits past the hub's own limit.
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        // Opening the durable can change the running writer's filters.
        let early = if self.standby {
            None
        } else {
            Some(self.hub.consume(durable, filters).await?)
        };
        let (hub, durable, filters) = (self.hub.clone(), durable.to_owned(), filters.to_vec());
        let mut live = self.live.clone();
        let (ahead, projector) = (self.hub.clone(), self.projector.clone());
        let opened = async move {
            if live.wait_for(|live| *live).await.is_err() {
                // The start failed, and the service is being stopped.
                std::future::pending::<()>().await;
            }
            match early {
                Some(events) => events,
                None => hub
                    .consume(&durable, &filters)
                    .await
                    .unwrap_or_else(|e| stream::iter([Err(e)]).boxed()),
            }
        };
        let events = stream::once(opened).flatten().then(move |event| {
            let (hub, projector) = (ahead.clone(), projector.clone());
            async move {
                if let Ok(delivery) = &event {
                    projector.ahead(hub.as_ref(), delivery).await;
                }
                event
            }
        });
        Ok(events.boxed())
    }

    fn identity(&self) -> &str {
        self.hub.identity()
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }
    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        if !self.standby && event.kind == UP && !*self.live.borrow() {
            // The kit does not read the receipt of its `up`.
            let receipt = SendReceipt {
                id: event.id.clone().unwrap_or_default(),
                place: Place::new(EVENTS, 0),
                duplicate: false,
            };
            *self.up.lock().unwrap_or_else(PoisonError::into_inner) = Some(event);
            return Ok(receipt);
        }
        self.hub.publish(event).await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        self.hub.request(request, until).await
    }
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        let requests = self.hub.requests(unit).await?;
        if !self.standby {
            return Ok(requests);
        }
        let live = self.live.clone();
        let delay = hgl_ai_kit::tuning::Tuning::default().return_after();
        Ok(requests
            .filter_map(move |request| {
                let open = *live.borrow();
                async move {
                    let Ok(d) = &request else {
                        return Some(request);
                    };
                    if open
                        || d.message
                            .as_ref()
                            .is_ok_and(|m| m.env.kind == "req.state.health")
                    {
                        return Some(request);
                    }
                    if let Err(error) = d.nak(delay).await {
                        tracing::warn!(%error, "cannot return a request from standby");
                    }
                    None
                }
            })
            .boxed())
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }
    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }
    async fn control_inbox(&self, durable: &str, name: &str) -> Result<NoteInbox> {
        self.hub.control_inbox(durable, name).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn events_tail(&self) -> Result<Place> {
        self.hub.events_tail().await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.hub.stream_state(of).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        self.hub.event_next(filters, after, through).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.doc_create(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.hub.doc_update(name, value, revision).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.hub.doc_delete(name, revision).await
    }
    async fn doc_purge_before(&self, name: &str, keep: Revision, created: Time) -> Result<()> {
        self.hub.doc_purge_before(name, keep, created).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.hub.doc_watch_all(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Ctx, Handled, Service, Unit, hub::memory::MemoryHub};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn a_standby_tells_its_real_rate_and_what_is_left() {
        let (_, clock) = MemoryHub::scripted();
        let reading = Reading::default();
        let told = || reading.checks()[0].detail.clone();
        reading.begin(Arc::new(clock.clone()), true);
        reading.pace(BesideReads::default());
        let beside = reading.beside();
        assert_eq!(told(), "standby: reading");
        // A quick minute, then a hub that gives a tenth of what the rule allows.
        for (done, seconds) in [(0, 60), (60_000, 60), (66_000, 60), (72_000, 0)] {
            reading.step("events read", done, 100_000).await;
            clock.advance(Duration::seconds(seconds));
        }
        assert_eq!(
            told(),
            "standby: reading, 72000 of 100000 events read, 28000 left, 100.0 a second, \
             5 min to go at that; beside_reads_per_second is 1000"
        );
        // One that gives nothing more shows too.
        clock.advance(Duration::minutes(9));
        assert!(told().contains(" 10.0 a second"), "{}", told());
        reading.step("events folded", 0, 100_000).await;
        assert!(told().contains("100000 left;"), "{}", told());
        drop(beside);
        assert_eq!(told(), "standby: reading");
    }

    #[derive(Default)]
    struct Recovers(AtomicBool);

    #[async_trait]
    impl Unit for Recovers {
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            if self.0.swap(true, Ordering::Relaxed) {
                Handled::Done
            } else {
                Handled::Stuck("try again".into())
            }
        }
    }

    #[tokio::test]
    async fn gated_recovery_trims_history_after_ack_and_keeps_newer_write() {
        let (bus, clock) = MemoryHub::scripted();
        let hub = Arc::new(bus.connect("state"));
        let kind = "evt.state.jam";
        let sent = hub.publish(Draft::new(kind, json!({}))).await.unwrap();
        let name = format!("doc.state.stuck.{}", sent.id);
        let ack = bus.gate(&format!("ack:{}", sent.place));
        let (gated, gate) = gate(hub.clone(), Projector::default(), false);
        let retry = Duration::seconds(30);
        let mut running = Service::new("state", "v1", gated)
            .boot(clock.now(), None)
            .started(clock.now())
            .retry(retry)
            .consume(&[kind])
            .start(Recovers::default())
            .await
            .unwrap();
        gate.open(hub.as_ref()).await.unwrap();
        running.wait(|s| s.stuck.is_some()).await;
        let stuck = hub.doc_get(&name).await.unwrap().unwrap();

        clock.advance(retry);
        ack.reached().await;
        let past = hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(past.value["hold"], "past");
        assert_eq!(
            hub.doc_get_at(&name, stuck.revision).await.unwrap(),
            Some(stuck.clone())
        );
        let mut newer_value = past.value.clone();
        newer_value["why"] = json!("a newer write");
        let newer_revision = hub
            .doc_update(&name, newer_value.clone(), past.revision)
            .await
            .unwrap();
        let newer = hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(newer.revision, newer_revision);
        assert_eq!(newer.value, newer_value);

        ack.open();
        running.wait(|s| !s.handled.is_empty()).await;
        assert_eq!(hub.doc_get_at(&name, stuck.revision).await.unwrap(), None);
        assert_eq!(
            hub.doc_get_at(&name, past.revision).await.unwrap(),
            Some(past)
        );
        assert_eq!(hub.doc_get(&name).await.unwrap(), Some(newer));
        running.stop().await.unwrap();
    }
}
