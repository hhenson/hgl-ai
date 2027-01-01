//! A start of the unit: what it reads from the hub, and what it does where an answer is late.

use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use futures::future::join;
use hgl_ai_kit::{
    Clock, Deliveries, Doc, EventStep, Held, HeldKeys, Revision, Revisions, SendReceipt, Time,
    hub::{Result, memory::MemoryClient},
};
use hgl_ai_owner::index::Index;
use tokio::sync::watch;

use super::{
    search::{day, ids, lines},
    *,
};

/// The hub as the unit has it, with a list of what is read from it.
struct Reads {
    hub: MemoryClient,
    seen: watch::Sender<Vec<String>>,
    /// The next of these reads gets no answer.
    late: Mutex<Option<String>>,
}

fn began(seen: &[String], start: &str) -> usize {
    seen.iter().filter(|read| read.starts_with(start)).count()
}

impl Reads {
    fn of(fleet: &Fleet) -> Arc<Self> {
        Arc::new(Self {
            hub: fleet.bus.connect("owner"),
            seen: watch::Sender::default(),
            late: Mutex::default(),
        })
    }

    async fn start(self: &Arc<Self>) -> Running {
        let started = service::start(self.clone(), Arc::new(Live::default())).await;
        started.unwrap()
    }

    fn read(&self, what: &str, name: &str) -> Result<()> {
        let read = format!("{what} {name}");
        let mut late = self.late.lock().unwrap_or_else(PoisonError::into_inner);
        let fails = late.take_if(|late| *late == read).is_some();
        self.seen.send_modify(|seen| seen.push(read));
        match fails {
            false => Ok(()),
            true => Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "no answer in time".into(),
            }),
        }
    }

    fn late(&self, read: &str) {
        *self.late.lock().unwrap() = Some(read.to_owned());
    }

    /// How many reads began with `start`.
    fn count(&self, start: &str) -> usize {
        began(&self.seen.borrow(), start)
    }

    /// Wait until `n` reads began with `start`.
    async fn until(&self, start: &str, n: usize) {
        let mut seen = self.seen.subscribe();
        drop(seen.wait_for(|seen| began(seen, start) >= n).await);
    }
}

#[async_trait]
impl Hub for Reads {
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

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }

    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer_if_empty(request, body).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.read("fetch", id)?;
        self.hub.fetch(id).await
    }

    async fn events_tail(&self) -> Result<Place> {
        self.hub.events_tail().await
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        self.read("event", &filters.concat())?;
        self.hub.event_next(filters, after, through).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.read("get", name)?;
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

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }

    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.hub.doc_watch_all(prefix).await
    }

    async fn doc_hold(&self, prefix: &str) -> Result<Held> {
        self.hub.doc_hold(prefix).await
    }

    async fn doc_hold_keys(&self, prefix: &str) -> Result<HeldKeys> {
        self.hub.doc_hold_keys(prefix).await
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.read("keys", prefix)?;
        self.hub.doc_keys(prefix).await
    }
}

const DAY: &str = "2026-12-18";

/// A fleet with the question [`Q`], a thread with more messages than its record keeps, and a day.
/// The unit is stopped. The long thread's id is given too.
async fn stopped() -> (Fleet, String) {
    let fleet = Fleet::new().await;
    let line = json!([{ "at": "20261218T000000Z", "kind": "rule", "text": "A rule." }]);
    fleet.writes_day(DAY, day(DAY, line)).await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let long = fleet.said("r-0", start("Long")).await;
    for n in 1..52 {
        let later = say(&long, &format!("message {n}"));
        fleet.said(&format!("s-{n}"), later).await;
    }
    fleet.check("h-0", "inputs").await;
    up.stop().await.unwrap();
    (fleet, long)
}

/// The unit ends once its event is out and before it has cleared up. At its next start it asks for
/// that event by its id, however many came meanwhile, and reads no event of others.
#[tokio::test]
async fn its_own_event_is_asked_for_by_its_id() {
    for decides in [false, true] {
        let (fleet, long) = stopped().await;
        let (body, kind) = match decides {
            false => (accept(Q), "evt.owner.answer"),
            true => (decide(&long, "Release weekly."), "evt.owner.decided"),
        };
        let request = json!({ "env": { "id": "r-1", "kind": "req.owner.answer", "v": 1,
            "time": "20261218T182000Z", "sender": "console" }, "body": body });
        let request = Message::decode(request.to_string().as_bytes(), Place::new("REQ", 1));
        let thread = if decides { long.as_str() } else { Q };
        // The record is written, then the event's place on it.
        fleet.bus.cut(&format!("doc.owner.thread.{thread}"), 1);
        let limits = Live::default().refresh().limits();
        let owner = fleet.owner();
        let taken = store::take(owner.as_ref(), &request.unwrap(), &limits, None).await;
        assert!(matches!(taken, Ok(store::Outcome::Unfinished(_))), "{kind}");
        for n in 0..20 {
            let (thread, id) = (format!("q-{n:08x}"), format!("ask-{n}0"));
            fleet.seat_says(worker(), &thread, &id, ask()).await;
        }
        let hub = Reads::of(&fleet);
        let _up = hub.start().await;
        assert!(fleet.pending().await.is_empty(), "{kind}");
        assert_eq!(fleet.sent(kind).len(), 1, "{kind}");
        assert_eq!((hub.count("event "), hub.count("fetch ")), (0, 1), "{kind}");
    }
}

/// Each answer that the start waits for can be late once. The unit is up all the same, takes the
/// owner's words, and reads the rest later.
#[tokio::test]
async fn one_late_answer_does_not_end_a_start() {
    let (_, long) = stopped().await;
    for late in [
        "newest:doc.owner.pending.".to_owned(),
        "newest:doc.owner.thread.".to_owned(),
        format!("get doc.owner.opened.{long}"),
        format!("keys doc.owner.whole.{long}."),
        "keys doc.state.day.".to_owned(),
        format!("get doc.state.day.{DAY}"),
    ] {
        let (fleet, same) = stopped().await;
        assert_eq!(same, long);
        let hub = Reads::of(&fleet);
        match late.starts_with("newest:") {
            true => fleet.bus.cut(&late, 0),
            false => hub.late(&late),
        }
        let _up = hub.start().await;
        fleet.said("r-1", accept(Q)).await;
        fleet.notes(1).await;
        // It has the threads, and the days once they are read again.
        fleet.finds(json!({})).await;
        fleet.clock.advance(Duration::seconds(30));
        let day = "get doc.state.day.";
        hub.until(day, 1 + usize::from(late.starts_with(day))).await;
        let v = fleet.finds(json!({})).await;
        assert_eq!((ids(&v).len(), lines(&v).len()), (2, 1), "{late}");
        let first = fleet.finds(json!({ "words": "\"message 1\"" })).await;
        assert_eq!(ids(&first), [long.as_str()], "{late}");
        let (level, detail) = fleet.check("h-1", "texts").await;
        assert_eq!(level, Level::Ok, "{late}: {detail}");
    }
}

/// While the threads are not read yet the unit takes the owner's words, sends their notes and
/// answers for its health. A search waits, and an import is to come again.
#[tokio::test]
async fn all_but_a_search_goes_on_while_the_threads_are_read() {
    let (fleet, long) = stopped().await;
    let gate = fleet.bus.gate("newest:doc.owner.thread.");
    let _up = fleet.start().await;
    gate.reached().await;
    let others = async {
        fleet.said("r-1", accept(Q)).await;
        fleet.said("r-2", say(&long, "And now?")).await;
        // The long thread's start and messages had theirs before.
        let notes = fleet.notes(54).await;
        assert_eq!(notes.len(), 54);
        let (level, detail) = fleet.check("h-1", "texts").await;
        assert_eq!(level, Level::Ok, "{detail}");
        assert!(detail.contains("still being read"), "{detail}");
        let old = json!({ "thread": {} });
        let old = fleet.request("operator", "req.owner.import", "i-1", old);
        assert_eq!(old.await.state, State::Refused);
        gate.open();
    };
    let words = json!({ "words": "\"and now\"" });
    let (found, ()) = join(fleet.finds(words), others).await;
    assert_eq!(ids(&found), [long.as_str()]);
    let (level, detail) = fleet.check("h-2", "texts").await;
    assert_eq!(level, Level::Ok, "{detail}");
    assert!(detail.contains("2 threads and 1 lines"), "{detail}");
}

/// A start has each record from one read of them all, and lists the days once.
#[tokio::test]
async fn a_start_reads_each_record_once() {
    let (fleet, _) = stopped().await;
    let hub = Reads::of(&fleet);
    let _up = hub.start().await;
    let v = fleet.finds(json!({})).await;
    assert_eq!((ids(&v).len(), lines(&v).len()), (2, 1));
    let records = ["get doc.owner.thread.", "keys doc.owner.thread."];
    assert_eq!(records.map(|read| hub.count(read)), [0, 0]);
    let days = ["get doc.state.day.", "keys doc.state.day."];
    assert_eq!(days.map(|read| hub.count(read)), [1, 1]);
}

/// The inputs and the acts on their way are followed: no look at them lists them from the hub, which
/// would read a marker for each that ever was.
#[tokio::test]
async fn what_is_on_its_way_is_not_listed_again() {
    let (fleet, _) = stopped().await;
    let hub = Reads::of(&fleet);
    let mut up = hub.start().await;
    fleet.said("r-1", accept(Q)).await;
    fleet.notes(1).await;
    // Another look for what is left, and a landing.
    fleet.clock.advance(Duration::seconds(61));
    let landed = json!({ "repo": "demo", "pr": 4, "sha": "a".repeat(40) });
    let lander = fleet.bus.connect("lander");
    let draft = Draft::new("evt.lander.landed", landed).id("l-1");
    lander.publish(draft).await.unwrap();
    handled(&mut up, "l-1").await;
    for check in ["inputs", "proposals"] {
        let (level, detail) = fleet.check(&format!("h-{check}"), check).await;
        assert_eq!(level, Level::Ok, "{detail}");
    }
    let lists = ["keys doc.owner.pending.", "keys doc.owner.doing."];
    assert_eq!(lists.map(|list| hub.count(list)), [0, 0]);
}

/// A read of the threads that is given up in the middle loses none: the next goes on with it.
#[tokio::test]
async fn a_read_that_is_given_up_loses_no_thread() {
    let (fleet, long) = stopped().await;
    let hub = fleet.owner();
    let index = Index::new(fleet.clock.now());
    let gate = fleet.bus.gate(&format!("get:doc.owner.opened.{long}"));
    tokio::select! {
        biased;
        read = index.refresh(hub.as_ref()) => panic!("{read:?}"),
        () = gate.reached() => {}
    }
    index.refresh(hub.as_ref()).await.unwrap();
    let held = index.held();
    assert_eq!(held.threads.keys().collect::<Vec<_>>(), [&long, Q]);
}
