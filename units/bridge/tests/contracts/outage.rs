//! A hub that goes away under a control seat (#3021): the seat loop waits up
//! to its lease deadline, and past it the service ends in the loop's error.
use super::*;
use hgl_ai_kit::hub::{self, Acker, KeyPart, Revision, Revisions, Seat, SendReceipt};
use hgl_ai_kit::{Answer, Deliveries, Delivery, Doc, Hub, HubError, Time};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// The point of a call, and the value that it writes.
type At = Box<dyn FnMut(&str, &Value) -> bool + Send>;

/// The bridge's connection, which goes away at a call and comes back when told.
#[derive(Clone)]
pub(super) struct Away {
    hub: Arc<dyn Hub>,
    down: Arc<Mutex<Option<At>>>,
    /// Whether the hub does what the first call asks, and only its answer is lost.
    done: bool,
    is_down: Arc<Mutex<bool>>,
    /// How many calls the hub did not answer.
    failed: Arc<watch::Sender<usize>>,
    /// The lists of the build records that were begun, and how many of them may end.
    lists: Arc<watch::Sender<(usize, usize)>>,
    /// How many of them have ended.
    listed: Arc<watch::Sender<usize>>,
    /// The reads of a build record.
    reads: Arc<Mutex<usize>>,
    /// The kit's `up`: it goes through, is to be kept back, or is.
    up: Arc<watch::Sender<Up>>,
    retirement: Option<Arc<Retirement>>,
}

#[derive(Default)]
struct Retirement {
    reader: &'static str,
    sent: tokio::sync::Notify,
    apply: tokio::sync::Notify,
    applied: std::sync::atomic::AtomicBool,
}

#[derive(Clone, Copy, PartialEq)]
enum Up {
    Goes,
    Stops,
    Stopped,
}

impl Away {
    pub(super) fn new(h: &H, done: bool) -> Self {
        Self::over(h.p.connect(&h.p.identity("bridge")), done)
    }
    pub(super) fn over(hub: Arc<dyn Hub>, done: bool) -> Self {
        Self {
            hub,
            down: Default::default(),
            done,
            is_down: Default::default(),
            failed: Arc::new(watch::Sender::new(0)),
            lists: Arc::new(watch::Sender::new((0, usize::MAX))),
            listed: Arc::new(watch::Sender::new(0)),
            reads: Default::default(),
            up: Arc::new(watch::Sender::new(Up::Goes)),
            retirement: None,
        }
    }
    /// How often a build record was read since this was last asked.
    pub(super) fn reads(&self) -> usize {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
    /// Each later list of the build records takes until it is let go.
    pub(super) fn lists_slowly(&self) {
        self.lists.send_replace((0, 0));
        self.listed.send_replace(0);
    }
    /// Wait until `n` of those lists have ended, and the bridge has what they gave.
    pub(super) async fn listed(&self, n: usize) {
        let mut listed = self.listed.subscribe();
        listed.wait_for(|ended| *ended >= n).await.unwrap();
    }
    /// Wait until `n` of those lists were begun.
    pub(super) async fn lists(&self, n: usize) {
        let mut lists = self.lists.subscribe();
        lists.wait_for(|(begun, _)| *begun >= n).await.unwrap();
    }
    pub(super) fn let_go(&self, n: usize) {
        self.lists.send_modify(|(_, ends)| *ends = n);
    }
    /// Go away at the first call for which `at` holds.
    pub(super) fn at(&self, at: impl FnMut(&str, &Value) -> bool + Send + 'static) {
        *self.down.lock().unwrap() = Some(Box::new(at));
    }
    /// Go away at no later call.
    #[cfg(feature = "integration")]
    fn stops_waiting(&self) {
        *self.down.lock().unwrap() = None;
    }
    #[cfg(feature = "integration")]
    fn went(&self) -> bool {
        *self.failed.borrow() > 0
    }
    pub(super) fn back(&self) {
        *self.is_down.lock().unwrap() = false;
    }
    pub(super) async fn fails(&self, calls: usize) {
        let mut failed = self.failed.subscribe();
        failed.wait_for(|n| *n >= calls).await.unwrap();
    }
    /// The hub stays away for `secs`: each try in that time fails.
    pub(super) async fn stays(&self, h: &H, secs: i64) {
        self.fails(1).await;
        for _ in 0..secs / 2 {
            let failed = *self.failed.borrow();
            h.p.clock.advance(chrono::Duration::seconds(2));
            self.fails(failed + 1).await;
        }
    }

    /// The deliveries of `inbox`, whose acknowledgements go away with the hub.
    fn held(&self, inbox: Deliveries) -> Deliveries {
        use futures::StreamExt;
        let away = self.clone();
        let held = move |d: Delivery| {
            let (subject, message, n) = (d.subject.clone(), d.message.clone(), d.delivered);
            let point = format!("ack:{}", d.place());
            let acker = AwayAck(away.clone(), point, d.into_acker());
            Delivery::new(subject, message, n, Box::new(acker))
        };
        inbox.map(move |d| d.map(&held)).boxed()
    }

    async fn call<T>(
        &self,
        point: &str,
        value: &Value,
        call: impl Future<Output = hub::Result<T>>,
    ) -> hub::Result<T> {
        let first = {
            let mut down = self.down.lock().unwrap();
            let first = down.as_mut().is_some_and(|at| at(point, value));
            if first {
                *down = None;
                *self.is_down.lock().unwrap() = true;
            }
            first
        };
        if !*self.is_down.lock().unwrap() {
            return call.await;
        }
        if first && self.done {
            call.await?;
        }
        self.failed.send_modify(|n| *n += 1);
        Err(HubError::Unreachable {
            url: "memory".into(),
            reason: format!("{point}: timed out"),
        })
    }

    async fn list_call<T>(
        &self,
        prefix: &str,
        call: impl Future<Output = hub::Result<T>>,
    ) -> hub::Result<T> {
        let builds = prefix == "doc.builder.build.";
        if builds {
            self.lists.send_modify(|(begun, _)| *begun += 1);
            let mut lists = self.lists.subscribe();
            let n = lists.borrow().0;
            lists.wait_for(|(_, ends)| *ends >= n).await.unwrap();
        }
        let names = self.call(prefix, &Value::Null, call).await;
        if builds {
            self.listed.send_modify(|ended| *ended += 1);
        }
        names
    }
}

struct AwayAck(Away, String, Box<dyn Acker>);

#[async_trait::async_trait]
impl Acker for AwayAck {
    async fn ack(&self) -> hub::Result<()> {
        self.0.call(&self.1, &Value::Null, self.2.ack()).await
    }
    async fn nak(&self, delay: std::time::Duration) -> hub::Result<()> {
        self.0.call(&self.1, &Value::Null, self.2.nak(delay)).await
    }
    async fn term(&self) -> hub::Result<()> {
        self.0.call(&self.1, &Value::Null, self.2.term()).await
    }
    async fn in_progress(&self) -> hub::Result<()> {
        self.0
            .call(&self.1, &Value::Null, self.2.in_progress())
            .await
    }
    fn superseded(self: Box<Self>) {
        self.2.superseded();
    }
}

#[async_trait::async_trait]
impl Hub for Away {
    fn identity(&self) -> &str {
        self.hub.identity()
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }
    async fn publish(&self, event: Draft) -> hub::Result<SendReceipt> {
        let (kind, body) = (event.kind.clone(), event.body.clone());
        if kind == "evt.bridge.up" && *self.up.borrow() == Up::Stops {
            self.up.send_replace(Up::Stopped);
            std::future::pending::<()>().await;
        }
        self.call(&kind, &body, self.hub.publish(event)).await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> hub::Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> hub::Result<SendReceipt> {
        self.hub.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: Time) -> hub::Result<Answer> {
        self.hub.request(request, until).await
    }
    async fn requests(&self, unit: &str) -> hub::Result<Deliveries> {
        self.hub.requests(unit).await
    }
    async fn pass(&self, request: &Message, host: &str) -> hub::Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.hub.answer(request, body).await
    }
    async fn answer_once(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.hub.answer_once(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        Ok(self.held(self.hub.consume(durable, filters).await?))
    }
    async fn note_readers(&self) -> hub::Result<Vec<(String, Vec<String>)>> {
        self.hub.note_readers().await
    }

    async fn retire_note_reader(
        &self,
        durable: &str,
        after: std::time::Duration,
        empty_only: bool,
    ) -> hub::Result<bool> {
        let update = self.hub.retire_note_reader(durable, after, empty_only);
        if let Some(gate) = &self.retirement
            && durable == gate.reader
        {
            gate.sent.notify_one();
            gate.apply.notified().await;
            let applied = update.await?;
            gate.applied
                .store(applied, std::sync::atomic::Ordering::Relaxed);
            return Ok(applied);
        }
        update.await
    }

    async fn expiring_note_inbox(
        &self,
        durable: &str,
        seat: &Seat,
        idle: std::time::Duration,
    ) -> hub::Result<hub::NoteInbox> {
        self.hub.expiring_note_inbox(durable, seat, idle).await
    }

    async fn expiring_control_inbox(
        &self,
        durable: &str,
        name: &str,
        idle: std::time::Duration,
    ) -> hub::Result<hub::NoteInbox> {
        let mut inbox = self.hub.expiring_control_inbox(durable, name, idle).await?;
        inbox.deliveries = self.held(inbox.deliveries);
        Ok(inbox)
    }

    async fn control_inbox(&self, durable: &str, name: &str) -> hub::Result<hub::NoteInbox> {
        let mut inbox = self.hub.control_inbox(durable, name).await?;
        inbox.deliveries = self.held(inbox.deliveries);
        Ok(inbox)
    }
    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        self.call(id, &Value::Null, self.hub.fetch(id)).await
    }
    async fn note_inbox(&self, durable: &str, seat: &Seat) -> hub::Result<hub::NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }
    async fn read_at(&self, place: &Place) -> hub::Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn events_tail(&self) -> hub::Result<Place> {
        self.hub.events_tail().await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> hub::Result<hub::EventStep> {
        self.hub.event_next(filters, after, through).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> hub::Result<()> {
        self.hub.doc_delete(name, revision).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        if name.starts_with("doc.builder.build.") {
            *self.reads.lock().unwrap() += 1;
        }
        self.call(name, &Value::Null, self.hub.doc_get(name)).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> hub::Result<Revision> {
        let write = self.hub.doc_create(name, value.clone());
        self.call(name, &value, write).await
    }
    async fn doc_update(&self, name: &str, value: Value, at: Revision) -> hub::Result<Revision> {
        let write = self.hub.doc_update(name, value.clone(), at);
        self.call(name, &value, write).await
    }
    async fn doc_watch(&self, name: &str) -> hub::Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn stream_state(&self, of: &str) -> hub::Result<hub::StreamState> {
        self.hub.stream_state(of).await
    }
    async fn doc_watch_all(&self, prefix: &str) -> hub::Result<Revisions> {
        self.hub.doc_watch_all(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        self.list_call(prefix, self.hub.doc_keys(prefix)).await
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> hub::Result<KeyPart> {
        self.list_call(prefix, self.hub.doc_keys_from(prefix, from))
            .await
    }
}

/// A hub over [`MemoryHub`] whose `doc_keys_from` returns a paged part and refuses `doc_keys`.
pub(crate) struct PagedOnce {
    inner: Arc<dyn Hub>,
}

impl PagedOnce {
    pub(crate) fn new(inner: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

#[async_trait::async_trait]
impl Hub for PagedOnce {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn host(&self) -> Option<&str> {
        self.inner.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.inner.clock()
    }
    async fn publish(&self, _: Draft) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn send_note(&self, _: &str, _: Draft) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn send_note_to(&self, _: &Seat, _: Draft) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn request(&self, _: Draft, _: Time) -> hub::Result<Answer> {
        unimplemented!()
    }
    async fn requests(&self, unit: &str) -> hub::Result<Deliveries> {
        self.inner.requests(unit).await
    }
    async fn pass(&self, _: &Message, _: &str) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn answer(&self, _: &Message, _: Value) -> hub::Result<()> {
        panic!("answer must not be called")
    }
    async fn answer_once(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.inner.answer_once(request, body).await
    }
    async fn consume(&self, _: &str, _: &[String]) -> hub::Result<Deliveries> {
        unimplemented!()
    }
    async fn fetch(&self, _: &str) -> hub::Result<Option<Message>> {
        unimplemented!()
    }
    async fn settled(&self, _: &str, _: &str, _: &Place) -> hub::Result<bool> {
        unimplemented!()
    }
    async fn doc_get(&self, _: &str) -> hub::Result<Option<Doc>> {
        unimplemented!()
    }
    async fn doc_get_at(&self, _: &str, _: Revision) -> hub::Result<Option<Doc>> {
        unimplemented!()
    }
    async fn doc_create(&self, _: &str, _: Value) -> hub::Result<Revision> {
        unimplemented!()
    }
    async fn doc_update(&self, _: &str, _: Value, _: Revision) -> hub::Result<Revision> {
        unimplemented!()
    }
    async fn doc_watch(&self, _: &str) -> hub::Result<Revisions> {
        unimplemented!()
    }
    async fn doc_keys(&self, _: &str) -> hub::Result<Vec<String>> {
        panic!("unpaged doc_keys must not be called")
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> hub::Result<KeyPart> {
        Ok(KeyPart {
            names: vec![from.unwrap_or(prefix).into()],
            next: Some(format!("{prefix}next")),
        })
    }
}

pub(crate) async fn check_forwarded_once_and_paging(
    wrap: impl FnOnce(Arc<dyn Hub>) -> Arc<dyn Hub>,
) {
    use futures::StreamExt;
    let (memory, clock) = MemoryHub::scripted();
    let inner = Arc::new(memory.connect("bridge"));
    let mut requests = inner.requests("bridge").await.unwrap();
    let (mut env, body) = Draft::new("req.bridge.run", json!({}))
        .id("req-once")
        .stamp("operator", &clock);
    let subject = "_INBOX.operator.req-once".to_string();
    env.until = Some(clock.now() + chrono::Duration::minutes(1));
    env.reply = Some(subject.clone());
    let injected = Message {
        env,
        body,
        place: Place::new("REQ", 0),
    };
    memory.inject(&injected.env.kind, injected.encode());
    let delivery = requests.next().await.unwrap().unwrap();
    let request = delivery.message.as_ref().unwrap();

    let wrapped = wrap(PagedOnce::new(inner));
    let first = kit::Reply::value(json!("first")).body(&request.env.id);
    let second = kit::Reply::value(json!("second")).body(&request.env.id);
    wrapped.answer_once(request, first.clone()).await.unwrap();
    wrapped.answer_once(request, second).await.unwrap();
    assert_eq!(memory.take_reply(&subject).unwrap().body, first);
    delivery.ack().await.unwrap();

    let part = wrapped
        .doc_keys_from("doc.demo.", Some("doc.demo.b"))
        .await
        .unwrap();
    assert_eq!(
        part,
        KeyPart {
            names: vec!["doc.demo.b".into()],
            next: Some("doc.demo.next".into()),
        }
    );
}

#[tokio::test(start_paused = true)]
async fn away_forwards_answer_once_and_doc_keys_from() {
    let mut captured: Option<Away> = None;
    check_forwarded_once_and_paging(|inner| {
        let away = Away::over(inner, false);
        captured = Some(away.clone());
        Arc::new(away)
    })
    .await;
    let away = captured.unwrap();
    away.at(|point, _| point == "doc.demo.");
    assert!(matches!(
        away.doc_keys_from("doc.demo.", Some("doc.demo.b")).await,
        Err(HubError::Unreachable { .. })
    ));
    away.back();
    assert_eq!(
        away.doc_keys_from("doc.demo.", Some("doc.demo.b"))
            .await
            .unwrap(),
        KeyPart {
            names: vec!["doc.demo.b".into()],
            next: Some("doc.demo.next".into()),
        }
    );
}

impl H {
    async fn start_on(&self, hub: &Away) -> Running {
        Bridge::start(
            Arc::new(hub.clone()),
            self.opts.clone(),
            self.p.clock.now(),
            None,
        )
        .await
        .unwrap()
    }
    /// The hub is back, and the next try finds it.
    fn again(&self, hub: &Away) {
        hub.back();
        self.p.clock.advance(chrono::Duration::seconds(2));
    }
    fn beat(&self) {
        self.p.clock.advance(chrono::Duration::seconds(30));
    }
    async fn refreshed(&self, past: u64) {
        self.p
            .hub
            .until(|hub| {
                hub.writes()
                    .iter()
                    .any(|w| w.name == SEAT && w.revision.0 > past)
            })
            .await;
    }
    async fn revision(&self) -> u64 {
        let hub = self.p.connect(&self.p.identity("bridge"));
        hub.doc_get(SEAT).await.unwrap().unwrap().revision.0
    }
    #[cfg(feature = "integration")]
    async fn idle_after_a_turn(&self) {
        self.p
            .hub
            .until(|hub| {
                let beats = messages(hub, "evt.bridge.seat");
                beats.iter().any(|b| b.body["state"] == "busy")
                    && beats.last().is_some_and(|b| b.body["state"] == "idle")
            })
            .await;
    }
    fn states(&self, note: &str, state: &str) -> usize {
        let events = self.events("evt.bridge.note").into_iter();
        events
            .filter(|e| e.body["note"] == note && e.body["state"] == state)
            .count()
    }
}

const BUILD: &str = "20261217-000000-aaaaaa";

async fn waiting_desk(h: &H) {
    let hub = h.p.connect(&h.p.identity("bridge"));
    hub.doc_create(
        SEAT,
        json!({"seat":{"kind":"control","name":"desk"},
        "asks":[{"kind":"build","id":"old","ref":BUILD}]}),
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_slow_initial_read_does_not_age_a_new_claim() {
    let mut h = H::new(json!([])).await;
    let gate = h.p.hub.gate(&format!("get:{SEAT}"));
    let mut running = h.start().await;
    gate.reached().await;
    h.p.clock.advance(chrono::Duration::seconds(95));
    gate.open();
    h.state("idle", None).await;
    h.check_loop(&mut running).await;
    let before = h.revision().await;
    h.beat();
    h.refreshed(before).await;
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_second_stop_interrupts_a_request_that_never_answers() {
    let mut h = H::new(json!([])).await;
    waiting_desk(&h).await;
    let (send, signals) = tokio::sync::mpsc::unbounded_channel();
    let signals = futures::stream::unfold(signals, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });
    let served = tokio::spawn(Bridge::serve_signals(
        h.p.connect(&h.p.identity("bridge")),
        h.opts.clone(),
        h.p.clock.now(),
        None,
        signals,
    ));
    h.state("waiting", None).await;
    let read = h.p.hub.gate(&format!("get:doc.builder.build.{BUILD}"));
    h.p.ask("bridge", "run", cancel("old", "desk")).unwrap();
    read.reached().await;
    send.send(()).unwrap();
    send.send(()).unwrap();
    served.await.unwrap().unwrap();
    h.check();
}

async fn two_desks(h: &H) {
    let mut config = rules(json!([]));
    let mut row = config["seat"][0].clone();
    row["name"] = json!("other");
    config["seat"].as_array_mut().unwrap().push(row);
    h.change(config).await;
}

#[tokio::test(start_paused = true)]
async fn a_forced_stop_keeps_the_lock_through_retirement_before_rebinding() {
    stop_during_retirement("old", "control-old").await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_renewal_cannot_cancel_an_idle_desks_retirement() {
    stop_during_retirement("desk", "control-desk").await;
}

async fn stop_during_retirement(name: &str, reader: &'static str) {
    use futures::StreamExt;
    let mut h = H::new(json!([])).await;
    let mut hub = Away::new(&h, false);
    let gate = Arc::new(Retirement {
        reader,
        ..Default::default()
    });
    hub.retirement = Some(gate.clone());
    let direct = name == "desk";
    if direct {
        two_desks(&h).await;
    } else {
        drop(hub.control_inbox(reader, name).await.unwrap());
    }
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (cut, cutting) = tokio::sync::oneshot::channel();
    let failure = hub.clone();
    let signals = futures::stream::once(async { stopped.await.unwrap() }).chain(
        futures::stream::once(async move {
            if direct {
                failure.fails(1).await;
            }
            cut.send(()).unwrap()
        }),
    );
    let served = tokio::spawn(Bridge::serve_signals(
        Arc::new(hub.clone()),
        h.opts.clone(),
        h.p.clock.now(),
        None,
        signals,
    ));
    if direct {
        h.p.hub
            .until(|hub| messages(hub, "evt.bridge.seat").len() >= 2)
            .await;
        stop.send(()).unwrap();
        gate.sent.notified().await;
        // The first signal is releasing desk. With no running turn,
        // the other keeper ends the step on its first unreachable write.
        hub.at(|point, value| point == "doc.bridge.seat.control.other" && value.is_object());
        h.beat();
    } else {
        h.state("idle", None).await;
        gate.sent.notified().await;
        stop.send(()).unwrap();
    }
    cutting.await.unwrap();
    let free = || workers::handover::seat_free(&h.opts.data_dir, name);
    assert!(!free());
    gate.apply.notify_one();
    served.await.unwrap().unwrap();
    assert!(free());
    assert!(gate.applied.load(std::sync::atomic::Ordering::Relaxed));
    let idle = std::time::Duration::from_secs(600);
    let _rebound = hub
        .expiring_control_inbox(reader, name, idle)
        .await
        .unwrap();
    h.p.clock.advance(chrono::Duration::seconds(11));
    assert!(
        hub.note_readers()
            .await
            .unwrap()
            .iter()
            .any(|(name, _)| name == reader)
    );
    h.check();
}

/// The run request holds the desk record through a read of an unrelated
/// build. Even that desk keeps its lease while another renewal is stuck.
#[tokio::test(start_paused = true)]
async fn a_blocked_request_and_a_slow_desk_do_not_delay_other_renewals() {
    let mut h = H::new(json!([])).await;
    two_desks(&h).await;
    waiting_desk(&h).await;
    let mut running = h.start().await;
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.seat").len() >= 2)
        .await;
    h.check_loop(&mut running).await;
    let read = h.p.hub.gate(&format!("get:doc.builder.build.{BUILD}"));
    let id = h.p.ask("bridge", "run", cancel("old", "desk")).unwrap();
    read.reached().await;
    let slow = h.p.hub.gate("put:doc.bridge.seat.control.other");
    let before = h.revision().await;
    h.beat();
    slow.reached().await;
    h.refreshed(before).await;
    slow.open();
    for _ in 0..4 {
        let before = h.revision().await;
        h.beat();
        h.refreshed(before).await;
    }
    assert!(h.p.reply(&id).is_none());
    read.open();
    running.wait(|s| s.answered.contains(&id)).await;
    running.stop().await.unwrap();
    h.check();
}

/// The refresh falls into an outage that ends inside the lease. The same
/// process holds the seat after it, and takes a note.
#[tokio::test(start_paused = true)]
async fn a_seat_outlives_an_outage_shorter_than_its_lease() {
    let _tree = scope::shared(&contracts(), false);
    for done in [false, true] {
        let mut h = H::new(json!([hold()])).await;
        let hub = Away::new(&h, done);
        let mut running = h.start_on(&hub).await;
        h.state("held", Some(0)).await;
        h.check_loop(&mut running).await;
        let before = h.revision().await;
        hub.at(|point, value| point == SEAT && value.is_object());
        h.beat();
        hub.stays(&h, 56).await;
        h.again(&hub);
        h.refreshed(before).await;
        h.check_loop(&mut running).await;
        h.send("after").await;
        h.state("held", Some(1)).await;
        assert_eq!(h.record().await["serving"], PLAYED_HOST);
        running.stop().await.unwrap();
        h.check();
    }
}

/// Past the lease deadline the seats stop, and so does the service: `join`
/// gives the reason, for a process that its manager starts again.
#[tokio::test(start_paused = true)]
async fn an_outage_longer_than_the_lease_ends_the_service() {
    let mut h = H::new(json!([hold()])).await;
    let hub = Away::new(&h, false);
    let mut running = h.start_on(&hub).await;
    h.state("held", Some(0)).await;
    h.check_loop(&mut running).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    h.beat();
    hub.stays(&h, 58).await;
    h.p.clock.advance(chrono::Duration::seconds(2));
    let ended = running.join().await.unwrap_err();
    assert!(
        matches!(&ended, HubError::Unreachable { reason, .. }
            if reason.starts_with("seat lease refresh overdue") && reason.contains(SEAT)),
        "{ended}"
    );
    h.check();
}

/// The program ends with the loop, in the hub's own failure: its exit code
/// says that the hub was away.
#[tokio::test(start_paused = true)]
async fn an_outage_longer_than_the_lease_ends_a_served_bridge() {
    let h = H::new(json!([hold()])).await;
    let hub = Away::new(&h, false);
    let (_stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(Bridge::serve(
        Arc::new(hub.clone()),
        h.opts.clone(),
        h.p.clock.now(),
        None,
        async { stopped.await.unwrap() },
    ));
    h.state("held", Some(0)).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    h.beat();
    hub.stays(&h, 58).await;
    h.p.clock.advance(chrono::Duration::seconds(2));
    let ended = served.await.unwrap().unwrap_err();
    assert!(
        format!("{ended:#}").contains("seat loop stopped"),
        "{ended:#}"
    );
    assert_eq!(hgl_ai_kit::command::exit_code_for(&ended), 10, "{ended:#}");
}

/// The service's own calls wait for the hub beside the loop's, such as those of a
/// request that came in time. The reason names the refresh that was overdue, not them.
#[tokio::test(start_paused = true)]
async fn the_reason_of_an_outage_is_the_seats_own_call() {
    let mut h = H::new(json!([hold()])).await;
    let hub = Away::new(&h, false);
    let (_stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(Bridge::serve(
        Arc::new(hub.clone()),
        h.opts.clone(),
        h.p.clock.now(),
        None,
        async { stopped.await.unwrap() },
    ));
    h.state("held", Some(0)).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    h.beat();
    hub.fails(1).await;
    h.p.ask("bridge", "run", cancel("none", "desk")).unwrap();
    // No time has passed since the refresh failed, so this is the request's.
    hub.fails(2).await;
    hub.stays(&h, 58).await;
    h.p.clock.advance(chrono::Duration::seconds(2));
    let ended = served.await.unwrap().unwrap_err();
    let ended = format!("{ended:#}");
    assert!(
        ended.contains("seat lease refresh overdue") && ended.contains(SEAT),
        "{ended}"
    );
}

/// A stop does not wait for a hub that is away: the loop gives its call up,
/// and the served bridge ends before the lease does.
#[tokio::test(start_paused = true)]
async fn a_stop_in_an_outage_ends_a_served_bridge() {
    let h = H::new(json!([hold()])).await;
    let hub = Away::new(&h, false);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(Bridge::serve(
        Arc::new(hub.clone()),
        h.opts.clone(),
        h.p.clock.now(),
        None,
        async { stopped.await.unwrap() },
    ));
    h.state("held", Some(0)).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    h.beat();
    hub.fails(1).await;
    stop.send(()).unwrap();
    tokio::select! {
        // It was asked to stop, so this is no failure.
        ended = served => ended.unwrap().unwrap(),
        () = hub.stays(&h, 50) => panic!("the stop waited for the hub"),
    }
}

/// The service still waits for the hub to take its `up`, and a stop drops that start. The
/// seat loop would have had a turn by then.
#[tokio::test(start_paused = true)]
async fn no_seat_is_taken_before_the_service_is_up() {
    let h = H::new(json!([])).await;
    h.send("early").await;
    let hub = Away::new(&h, false);
    hub.up.send_replace(Up::Stops);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(Bridge::serve(
        Arc::new(hub.clone()),
        h.opts.clone(),
        h.p.clock.now(),
        None,
        async { stopped.await.unwrap() },
    ));
    let mut up = hub.up.subscribe();
    up.wait_for(|up| *up == Up::Stopped).await.unwrap();
    // The logins are read beside the loop, so there was time for it too.
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.account").len() == 2)
        .await;
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
    assert!(h.p.hub.writes().iter().all(|w| w.name != SEAT));
    assert!(h.events("evt.bridge.turn").is_empty());
}

/// The hub comes back with the seat at another host.
#[tokio::test(start_paused = true)]
async fn a_lease_lost_in_an_outage_still_stops_the_seat() {
    let mut h = H::new(json!([hold()])).await;
    let hub = Away::new(&h, false);
    let mut running = h.start_on(&hub).await;
    h.state("held", Some(0)).await;
    h.check_loop(&mut running).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    h.beat();
    hub.stays(&h, 10).await;
    let other = h.p.connect("bridge.other");
    let doc = other.doc_get(SEAT).await.unwrap().unwrap();
    let mut value = doc.value;
    value["serving"] = json!("other");
    other.doc_update(SEAT, value, doc.revision).await.unwrap();
    h.again(&hub);
    let ended = running.join().await.unwrap_err();
    assert!(matches!(ended, HubError::Conflict { .. }), "{ended}");
    assert_eq!(h.record().await["serving"], "other");
    h.check();
}

/// A delivery is kept through an outage at each call that its taking makes.
#[tokio::test(start_paused = true)]
async fn a_delivery_is_kept_through_an_outage() {
    let _tree = scope::shared(&contracts(), false);
    for point in ["doc.bridge.note.one", "evt.bridge.note"] {
        for done in [false, true] {
            let mut h = H::new(json!([hold()])).await;
            let hub = Away::new(&h, done);
            let mut running = h.start_on(&hub).await;
            h.state("held", Some(0)).await;
            h.check_loop(&mut running).await;
            hub.at(move |at, _| at == point);
            let place = h.send("one").await;
            hub.stays(&h, 10).await;
            h.again(&hub);
            h.state("held", Some(1)).await;
            assert_eq!(h.states("one", "taken"), 1);
            assert!(h.p.hub.events(&place).is_empty());
            running.stop().await.unwrap();
            h.check();
        }
    }
}

crate::integration_items!("tests_contracts_outage.rs");

/// The hub goes away at the first call from a note's arrival to its
/// acknowledgement, then at the second, and so on. Each time the note has one
/// turn, with one start and one end.
#[cfg(feature = "integration")]
async fn an_outage_at_any_call(done: bool) {
    let _tree = scope::shared(&contracts(), false);
    let mut calls: i32 = 0;
    loop {
        let mut h = H::new(json!([])).await;
        let hub = Away::new(&h, done);
        let mut running = h.start_on(&hub).await;
        h.state("idle", None).await;
        h.check_loop(&mut running).await;
        let mut left = calls;
        hub.at(move |_, _| {
            left -= 1;
            left < 0
        });
        let place = h.send("one").await;
        // The last call is the beat that says the seat is idle again.
        let quiet = async {
            h.ack(&place).await;
            h.idle_after_a_turn().await;
        };
        tokio::select! {
            biased;
            () = hub.fails(1) => {
                hub.stays(&h, 4).await;
                h.again(&hub);
            }
            () = quiet => hub.stops_waiting(),
        }
        h.ack(&place).await;
        h.idle_after_a_turn().await;
        h.check_loop(&mut running).await;
        let turns = h.events("evt.bridge.turn");
        let phases: Vec<_> = turns.iter().map(|t| t.body["phase"].clone()).collect();
        assert_eq!(phases, ["started", "ended"], "call {calls}: {turns:#?}");
        assert_eq!(turns[1].body["outcome"], "clean", "call {calls}");
        assert_eq!(h.roles.runs().len(), 1, "call {calls}");
        assert_eq!(h.states("one", "taken"), 1, "call {calls}");
        assert_eq!(h.states("one", "ended"), 1, "call {calls}");
        assert!(h.record().await.get("turn").is_none(), "call {calls}");
        running.stop().await.unwrap();
        h.check();
        if !hub.went() {
            break;
        }
        calls += 1;
    }
    assert!(calls > 10, "only {calls} calls");
}
