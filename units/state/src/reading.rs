//! How far the first read of the history is, for health, and the gate that
//! keeps the events and the unit's `up` back until it ends. Requests are
//! answered meanwhile.
use crate::{HostVersion, Projector, late, policy::Policy, saved::Fold, usual::Shown};
use async_trait::async_trait;
use chrono::Duration;
use futures::{StreamExt, stream};
use hgl_ai_kit::{
    Answer, Check, Clock, Deliveries, Doc, Draft, EventStep, Hub, KeyPart, Message, NoteInbox,
    Place, Revision, Revisions, Seat, SendReceipt, StreamState, Time, hub::EVENTS, hub::Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::sync::watch;

/// The check of `health.v1` that says how far the reading is.
const CHECK: &str = "picture";

/// The rate that health tells is that of this time before the question.
const WINDOW: Duration = Duration::minutes(1);
/// How far apart the states are that are kept for it.
const APART: Duration = Duration::seconds(5);

/// How far the counted step in work is.
struct Far {
    what: String,
    done: usize,
    total: usize,
    /// When `done` last changed.
    moved: Time,
    /// Earlier states, the oldest first: one from before the window, and those in it.
    before: VecDeque<(Time, usize)>,
}
impl Far {
    fn new(what: &str, done: usize, total: usize, now: Time) -> Self {
        Self {
            what: what.into(),
            done,
            total,
            moved: now,
            before: [(now, done)].into(),
        }
    }
    fn go(&mut self, done: usize, now: Time) {
        if done == self.done {
            return;
        }
        let last = self.before.back().map_or(self.moved, |(at, _)| *at);
        if self.moved > last && (self.moved - last >= APART || now - self.moved >= APART) {
            self.before.push_back((self.moved, self.done));
        }
        while self
            .before
            .get(1)
            .is_some_and(|(at, _)| *at <= now - WINDOW)
        {
            self.before.pop_front();
        }
        (self.done, self.moved) = (done, now);
    }
    /// None: it has only begun.
    fn rate(&self, now: Time) -> Option<f64> {
        if self.moved <= now - WINDOW {
            return Some(0.0);
        }
        let old = self.before.iter().rev();
        let mut old = old.skip_while(|(at, _)| *at > now - WINDOW);
        let (at, done) = old.next().or(self.before.front())?;
        // Nothing was done for some time after a state that is older than this.
        let seconds = (now - *at).min(WINDOW + APART).as_seconds_f64();
        (seconds >= 1.0).then(|| (self.done - done) as f64 / seconds)
    }
    fn told(&self, now: Time) -> String {
        let left = self.total.saturating_sub(self.done);
        let mut told = format!("{} of {} {}, {left} left", self.done, self.total, self.what);
        if let Some(rate) = self.rate(now) {
            told += &format!(", {rate:.1} a second");
            if rate > 0.0 {
                let minutes = (left as f64 / rate / 60.0).ceil();
                told += &format!(", {minutes} min to go at that");
            }
        }
        told
    }
}

/// How far a round beside the writer is, for the writer that waits for it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Progress {
    /// It reads the whole history, and not only what came since the last round.
    whole: bool,
    /// How many events it reads.
    size: u64,
    /// How many counted steps of it have begun, and how far the last one is.
    phase: u64,
    done: u64,
    steps: Steps,
}

/// The highest count of each step of a round, in the step's own unit: those that ended and
/// the one in work. A step that came more than once has a count for each time.
type Steps = BTreeMap<String, Vec<u64>>;

/// The furthest that the writer was told for one request.
///
/// Of later events, a round of fewer than each before is further, as the standby comes
/// closer; then a later step is, then a higher count. A read of the whole history can begin
/// again, when the history has grown. It is further by what no such read did before: a step
/// that none had, or a higher count in one. Work that is done again is not.
#[derive(Default)]
pub(super) struct Furthest {
    /// The highest counts of all reads of the whole history. None: none was told.
    whole: Option<Steps>,
    later: Option<Progress>,
}
impl Furthest {
    /// Whether `told` is further.
    pub fn take(&mut self, told: Progress) -> bool {
        if told.whole {
            let mut further = self.whole.is_none();
            let whole = self.whole.get_or_insert_default();
            for (what, counts) in told.steps {
                let best = whole.entry(what).or_default();
                for (n, done) in counts.into_iter().enumerate() {
                    match best.get_mut(n) {
                        Some(best) if done <= *best => continue,
                        Some(best) => *best = done,
                        None => best.push(done),
                    }
                    further = true;
                }
            }
            return further;
        }
        let key = |p: &Progress| (Reverse(p.size), p.phase, p.done);
        let further = self
            .later
            .as_ref()
            .is_none_or(|best| key(&told) > key(best));
        if further {
            self.later = Some(told);
        }
        further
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
    /// How many events that round reads, once it has listed them.
    size: Option<u64>,
    /// How many counted steps of it have begun, and the counts of each.
    phase: u64,
    steps: Steps,
    /// How many events were folded since the process began, each time that one was.
    folds: u64,
    /// When the next entry's turn is. It outlasts a round, so that short ones do not
    /// each begin with a read at once.
    turn: Option<Time>,
}

impl Now {
    /// A round begins, or begins again with the whole history.
    fn anew(&mut self) {
        (self.far, self.size, self.phase) = (None, None, 0);
        self.steps.clear();
        self.step = "the index is listed".into();
    }
    fn count(&mut self, what: &str, done: usize, total: usize) {
        self.step = format!("{done} of {total} {what}");
        let Some(clock) = self.clock.as_ref().filter(|_| self.beside) else {
            return;
        };
        let now = clock.now();
        match &mut self.far {
            Some(far) if far.what == what && far.done <= done => {
                far.total = total;
                far.go(done, now);
                if let Some(last) = self.steps.get_mut(what).and_then(|s| s.last_mut()) {
                    *last = done as u64;
                }
            }
            far => {
                *far = Some(Far::new(what, done, total, now));
                self.phase += 1;
                self.steps.entry(what.into()).or_default().push(done as u64);
            }
        }
    }
    /// With the real rate beside the one allowed, so that a slow hub shows (hgl-ai#8079).
    fn standby_told(&self) -> String {
        let mut told = "standby: reading".to_owned();
        if self.beside {
            let far = self.far.as_ref().zip(self.clock.as_ref());
            let far = far.map_or_else(|| self.step.clone(), |(far, c)| far.told(c.now()));
            told += &format!(", {far}");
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
        now.beside = true;
        now.anew();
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
        now.anew();
    }
    pub fn folded(&self) {
        self.now().whole = None;
    }
    pub fn pace(&self, pace: BesideReads) {
        self.now().pace = Some(pace);
    }
    /// None: no round is in work, or it has not listed its events yet.
    pub fn progress(&self) -> Option<Progress> {
        let now = self.now();
        let size = now.size.filter(|_| now.beside)?;
        Some(Progress {
            whole: now.whole.is_some(),
            size,
            phase: now.phase,
            done: now.far.as_ref().map_or(0, |far| far.done as u64),
            steps: now.steps.clone(),
        })
    }
    /// So many events are to be read. The first listing of a round tells its size.
    pub fn listed(&self, events: usize) {
        self.now().size.get_or_insert(events as u64);
    }
    pub fn fold_one(&self) {
        self.now().folds += 1;
    }
    pub fn folds(&self) -> u64 {
        self.now().folds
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
    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer_once(request, body).await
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
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
        self.hub.doc_keys_from(prefix, from).await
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
        let listing = "standby: reading, the index is listed; beside_reads_per_second is 1000";
        assert_eq!(told(), listing);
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
        // One that gives nothing more shows within a minute, and so does a new start.
        clock.advance(Duration::minutes(1));
        assert!(told().contains(" left, 0.0 a second;"), "{}", told());
        clock.advance(Duration::minutes(8));
        reading.step("events read", 78_500, 100_000).await;
        assert!(told().contains(" 100.0 a second"), "{}", told());
        reading.step("events folded", 0, 100_000).await;
        assert!(told().contains("100000 left;"), "{}", told());
        reading.whole("a skip came", None);
        assert_eq!(told(), listing);
        drop(beside);
        assert_eq!(told(), "standby: reading");
    }

    #[test]
    fn only_a_standby_that_comes_closer_is_further() {
        let mut furthest = Furthest::default();
        let mut take = |size, phase, done| {
            furthest.take(Progress {
                whole: false,
                size,
                phase,
                done,
                steps: Steps::new(),
            })
        };
        assert!(take(50, 1, 0));
        assert!(!take(50, 1, 0));
        assert!(take(50, 1, 7));
        assert!(take(50, 2, 0));
        // Rounds that come no closer, and one that does.
        assert!(!take(50, 1, 50));
        assert!(!take(60, 4, 60));
        assert!(take(49, 1, 0));
    }

    #[tokio::test]
    async fn a_whole_read_is_further_by_what_none_did_before() {
        let (_, clock) = MemoryHub::scripted();
        let reading = Reading::default();
        reading.begin(Arc::new(clock), true);
        let _beside = reading.beside();
        let mut furthest = Furthest::default();
        let (read, packed, saved) = ("events read", "parts compressed", "parts saved");
        // Each row: whether the read begins again, its steps since the last word, and
        // whether the word of them is further.
        type Row<'a> = (bool, &'a [(&'a str, usize)], bool);
        let rows: [Row; 12] = [
            (true, &[], true),
            (false, &[(read, 700)], true),
            (false, &[(read, 700)], false),
            // Nothing is told while the first step ends and the second is in work.
            (false, &[(read, 1_000), (packed, 20), (saved, 3)], true),
            (true, &[], false),
            (false, &[(read, 1_000)], false),
            (false, &[(read, 1_001)], true),
            (false, &[(read, 9_000), (packed, 20)], true),
            (false, &[(packed, 20)], false),
            // Fewer than the events that the read before had, and still new.
            (false, &[(packed, 21)], true),
            (false, &[(saved, 3)], false),
            // A step that comes once more in the same read.
            (false, &[(packed, 1)], true),
        ];
        for (n, (again, steps, further)) in rows.into_iter().enumerate() {
            if again {
                reading.whole("a skip came", None);
                reading.listed(1_000_000);
            }
            for (what, done) in steps {
                reading.step(what, *done, 1_000_000).await;
            }
            let told = reading.progress().unwrap();
            assert_eq!(furthest.take(told), further, "row {n}");
        }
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

    struct ForwardSpy {
        hub: Arc<dyn Hub>,
        key_calls: Mutex<Vec<(String, Option<String>)>>,
        answer_once_calls: Mutex<usize>,
        part: KeyPart,
    }

    #[async_trait]
    impl Hub for ForwardSpy {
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
            self.hub.requests(unit).await
        }
        async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
            self.hub.pass(request, host).await
        }
        async fn answer(&self, _request: &Message, _body: Value) -> Result<()> {
            Err(hgl_ai_kit::HubError::Invalid(
                "answer called instead of answer_once".into(),
            ))
        }
        async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
            *self.answer_once_calls.lock().unwrap() += 1;
            self.hub.answer_once(request, body).await
        }
        async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
            self.hub.consume(durable, filters).await
        }
        async fn fetch(&self, id: &str) -> Result<Option<Message>> {
            self.hub.fetch(id).await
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
        async fn doc_update(
            &self,
            name: &str,
            value: Value,
            revision: Revision,
        ) -> Result<Revision> {
            self.hub.doc_update(name, value, revision).await
        }
        async fn doc_watch(&self, name: &str) -> Result<Revisions> {
            self.hub.doc_watch(name).await
        }
        async fn doc_keys(&self, _prefix: &str) -> Result<Vec<String>> {
            Err(hgl_ai_kit::HubError::Invalid(
                "doc_keys called instead of doc_keys_from".into(),
            ))
        }
        async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
            self.key_calls
                .lock()
                .unwrap()
                .push((prefix.into(), from.map(str::to_owned)));
            Ok(self.part.clone())
        }
    }

    #[tokio::test]
    async fn gated_forwards_doc_keys_from_and_answer_once() {
        let (bus, clock) = MemoryHub::scripted();
        bus.only("req.state.>", &["asker"]);
        let asker = bus.connect("asker");
        let part = KeyPart {
            names: vec!["doc.state.event.00000000000000000002".into()],
            next: Some("doc.state.event.00000000000000000003".into()),
        };
        let spy = Arc::new(ForwardSpy {
            hub: Arc::new(bus.connect("state")),
            key_calls: Mutex::default(),
            answer_once_calls: Mutex::default(),
            part: part.clone(),
        });
        let (gated, _gate) = gate(spy.clone(), Projector::default(), false);

        let got = gated
            .doc_keys_from(
                "doc.state.event.",
                Some("doc.state.event.00000000000000000002"),
            )
            .await
            .unwrap();
        assert_eq!(got, part);
        assert_eq!(
            *spy.key_calls.lock().unwrap(),
            vec![(
                "doc.state.event.".into(),
                Some("doc.state.event.00000000000000000002".into())
            )]
        );

        let mut requests = gated.requests("state").await.unwrap();
        let id = "req-1";
        let first = hgl_ai_kit::Reply::value(json!("first")).body(id);
        let second = hgl_ai_kit::Reply::value(json!("second")).body(id);
        let until = clock.now() + Duration::minutes(1);
        let (answer, delivery) = tokio::try_join!(
            asker.request(Draft::new("req.state.ping", json!({})).id(id), until),
            async {
                let delivery = requests.next().await.unwrap()?;
                let req = delivery.message.as_ref().unwrap();
                gated.answer_once(req, first.clone()).await?;
                gated.answer_once(req, second).await?;
                Ok(delivery)
            }
        )
        .unwrap();
        delivery.ack().await.unwrap();
        assert_eq!(*spy.answer_once_calls.lock().unwrap(), 2);
        match answer {
            Answer::Reply(reply) => assert_eq!(reply.body, first),
            other => panic!("expected reply, got {other:?}"),
        }
    }
}
