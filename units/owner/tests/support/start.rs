//! A start of the unit: what it reads from the hub, and what it does where an answer is late.

use std::sync::Mutex;

use async_trait::async_trait;
use futures::future::join;
use hgl_ai_kit::hub::{Result, memory::MemoryClient};
use hgl_ai_owner::{
    find::find,
    index::Index,
    over::{Layer, Over},
};
use tokio::sync::watch;

use super::{
    import::answered,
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
    fn of(fleet: &Fleet) -> Arc<Over<Self>> {
        Arc::new(Over(Self {
            hub: fleet.bus.connect("owner"),
            seen: watch::Sender::default(),
            late: Mutex::default(),
        }))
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
impl Layer for Reads {
    fn hub(&self) -> &dyn Hub {
        &self.hub
    }

    async fn read(&self, what: &str, name: &str) -> Result<()> {
        let read = format!("{what} {name}");
        let late = self.late.lock().unwrap().take_if(|late| *late == read);
        self.seen.send_modify(|seen| seen.push(read));
        match late {
            None => Ok(()),
            Some(read) => Err(HubError::Unreachable {
                url: "memory".into(),
                reason: format!("no answer in time to {read}"),
            }),
        }
    }
}

async fn starts(hub: &Arc<Over<Reads>>) -> Running {
    let started = service::start(hub.clone(), Arc::new(Live::default())).await;
    started.unwrap()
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
        let _up = starts(&hub).await;
        assert!(fleet.pending().await.is_empty(), "{kind}");
        assert_eq!(fleet.sent(kind).len(), 1, "{kind}");
        // The hub of this test has no read of the events by their places.
        assert_eq!(hub.0.count("fetch "), 1, "{kind}");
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
            false => hub.0.late(&late),
        }
        let _up = starts(&hub).await;
        fleet.said("r-1", accept(Q)).await;
        fleet.notes(1).await;
        // It has the threads, and the days once they are read again.
        fleet.finds(json!({})).await;
        fleet.clock.advance(Duration::seconds(30));
        let day = "get doc.state.day.";
        hub.0
            .until(day, 1 + usize::from(late.starts_with(day)))
            .await;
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
    let brings = async |id: &str| {
        let old = json!({ "thread": answered("q-4567cdef") });
        fleet.request("operator", "req.owner.import", id, old).await
    };
    let others = async {
        fleet.said("r-1", accept(Q)).await;
        fleet.said("r-2", say(&long, "And now?")).await;
        // The long thread's start and messages had theirs before.
        let notes = fleet.notes(54).await;
        assert_eq!(notes.len(), 54);
        let (level, detail) = fleet.check("h-1", "texts").await;
        assert_eq!(level, Level::Ok, "{detail}");
        assert!(detail.contains("still being read"), "{detail}");
        let early = brings("i-1").await;
        assert!(refusal(&early).contains("still being read"), "{early:?}");
        gate.open();
    };
    let words = json!({ "words": "\"and now\"" });
    let (found, ()) = join(fleet.finds(words), others).await;
    assert_eq!(ids(&found), [long.as_str()]);
    let (level, detail) = fleet.check("h-2", "texts").await;
    assert_eq!(level, Level::Ok, "{detail}");
    assert!(detail.contains("2 threads and 1 lines"), "{detail}");
    let later = brings("i-2").await;
    assert_eq!(later.state, State::Done, "{later:?}");
}

/// A thread from before the projects were recorded is found by its project, also where the hub did not
/// take that write at first and the search comes before the next try. The search has the task go on,
/// and writes nothing itself.
#[tokio::test]
async fn a_search_wakes_the_first_read_and_waits_for_it() {
    let (fleet, _) = stopped().await;
    let name = format!("doc.owner.thread.{Q}");
    let owner = fleet.owner();
    let doc = owner.doc_get(&name).await.unwrap().unwrap();
    let mut old = doc.value;
    old.as_object_mut().unwrap().remove("projects");
    owner.doc_update(&name, old, doc.revision).await.unwrap();
    fleet.bus.cut(&name, 0);
    let (index, live) = (Index::new(fleet.clock.now()), Live::default());
    let tuning = Tuning::default();
    // It may not write what is the unit's.
    let reader = fleet.bus.connect("bridge.host-a");
    let search = async {
        index.failed().await;
        let texts = index.checks(tuning.slow())[1].clone();
        assert_eq!(texts.level, Level::Warn, "{}", texts.detail);
        assert!(texts.detail.contains("not every thread is read yet"));
        index.ready(&reader).await.unwrap();
        let body = json!({ "projects": ["demo"] });
        let v = find(&index.held(), &index.boot, &body, &tuning.found()).unwrap();
        assert_eq!(ids(&v), [Q]);
        let texts = index.checks(tuning.slow())[1].clone();
        assert_eq!(texts.level, Level::Ok, "{}", texts.detail);
    };
    let beside = join(
        index.read_threads(owner.as_ref(), &live),
        index.follow_days(owner.as_ref(), &live),
    );
    tokio::select! {
        _ = beside => unreachable!(),
        () = search => {}
    }
    assert_eq!(fleet.thread(Q).await["projects"], json!(["demo"]));
}

/// A start has each record from one read of them all, and lists the days once.
#[tokio::test]
async fn a_start_reads_each_record_once() {
    let (fleet, _) = stopped().await;
    let hub = Reads::of(&fleet);
    let _up = starts(&hub).await;
    let v = fleet.finds(json!({})).await;
    assert_eq!((ids(&v).len(), lines(&v).len()), (2, 1));
    let records = ["get doc.owner.thread.", "keys doc.owner.thread."];
    assert_eq!(records.map(|read| hub.0.count(read)), [0, 0]);
    let days = ["get doc.state.day.", "keys doc.state.day."];
    assert_eq!(days.map(|read| hub.0.count(read)), [1, 1]);
}

/// The inputs and the acts on their way are followed: no look at them lists them from the hub, which
/// would read a marker for each that ever was.
#[tokio::test]
async fn what_is_on_its_way_is_not_listed_again() {
    let (fleet, _) = stopped().await;
    let hub = Reads::of(&fleet);
    let mut up = starts(&hub).await;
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
    assert_eq!(lists.map(|list| hub.0.count(list)), [0, 0]);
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
