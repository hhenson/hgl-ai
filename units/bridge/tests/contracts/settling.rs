//! What a worker's note, its asks and its debts come to through a fault, a
//! restart or a bind (review 12494).
use super::*;
use hgl_ai_kit::hub::{self, NoteInbox, Revision, Revisions, SendReceipt};
use hgl_ai_kit::{Deliveries, Doc, Hub, HubError, Time};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

const OTHER: &str = "req-0205-aaaa";

/// One bridge's connection that loses reads: the memory hub cuts writes only.
struct Lossy {
    hub: Arc<dyn Hub>,
    /// The hub let these messages go.
    gone: Vec<&'static str>,
    /// The read of a document that fails, after some more of it.
    read: Mutex<Option<(String, usize)>>,
    /// That read has been made.
    made: watch::Sender<bool>,
    /// It fails only while this is true: a test holds it to order the hosts.
    open: watch::Sender<bool>,
}

impl Lossy {
    fn new(w: &W, host: &str, gone: Vec<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            hub: Arc::new(w.h.p.hub.connect(&format!("bridge.{host}"))),
            gone,
            read: Default::default(),
            made: watch::Sender::new(false),
            open: watch::Sender::new(true),
        })
    }
    fn lose(&self, name: &str, after: usize) {
        *self.read.lock().unwrap() = Some((name.into(), after));
    }
    fn lost(&self) -> bool {
        self.read.lock().unwrap().is_none()
    }
    /// How many reads the one to lose is away yet.
    fn left(&self) -> usize {
        self.read.lock().unwrap().as_ref().unwrap().1
    }
    /// Once the read to lose is made.
    async fn made(&self) {
        self.made.subscribe().wait_for(|made| *made).await.unwrap();
    }
}

#[async_trait::async_trait]
impl Hub for Lossy {
    fn identity(&self) -> &str {
        self.hub.identity()
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    async fn pass(&self, request: &Message, host: &str) -> hub::Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }
    async fn events_tail(&self) -> hub::Result<kit::Place> {
        self.hub.events_tail().await
    }
    async fn publish(&self, event: Draft) -> hub::Result<SendReceipt> {
        self.hub.publish(event).await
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
    async fn answer(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.hub.answer(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn note_inbox(&self, durable: &str, seat: &Seat) -> hub::Result<NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }
    async fn control_inbox(&self, durable: &str, name: &str) -> hub::Result<NoteInbox> {
        self.hub.control_inbox(durable, name).await
    }
    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        if self.gone.contains(&id) {
            return Ok(None);
        }
        self.hub.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> hub::Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        let fails = {
            let mut read = self.read.lock().unwrap();
            match &mut *read {
                Some((lost, 0)) if lost == name => {
                    *read = None;
                    true
                }
                Some((lost, after)) if lost == name => {
                    *after -= 1;
                    false
                }
                _ => false,
            }
        };
        if fails {
            self.made.send_replace(true);
            self.open.subscribe().wait_for(|open| *open).await.unwrap();
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: format!("a lost read of {name}"),
            });
        }
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> hub::Result<Revision> {
        self.hub.doc_create(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, at: Revision) -> hub::Result<Revision> {
        self.hub.doc_update(name, value, at).await
    }
    async fn doc_delete(&self, name: &str, at: Revision) -> hub::Result<()> {
        self.hub.doc_delete(name, at).await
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
        self.hub.doc_keys(prefix).await
    }
}

impl W {
    async fn start_on(&self, hub: Arc<Lossy>, opts: Options) -> Running {
        Bridge::start(hub, opts, self.h.p.clock.now(), None)
            .await
            .unwrap()
    }

    /// The other host's bridge, on a connection that loses reads.
    async fn second_on(&self, gone: Vec<&'static str>) -> (Running, Script) {
        let mut opts = on(&self.h.opts, "second");
        opts.data_dir.push("second");
        let head = self.h.opts.data_dir.join("head");
        let roles = Script::new(opts.data_dir.join("roles"), head, wrote(H2));
        opts.roles = roles.program();
        let hub = Lossy::new(self, "second", gone);
        (self.start_on(hub, opts).await, roles)
    }

    /// Wait until a note is queued at its worker.
    pub(super) async fn taken(&self, note: &str) {
        self.h
            .p
            .hub
            .until(|hub| {
                messages(hub, "evt.bridge.note")
                    .iter()
                    .any(|e| e.body["note"] == note && e.body["state"] == "taken")
            })
            .await;
    }

    fn layers(&self) -> Vec<Value> {
        let stored = self.h.p.hub.stored().into_iter();
        stored
            .filter_map(|s| s.decode().ok())
            .filter(|m| m.env.kind == "note.distil")
            .map(|m| m.body["layer"].clone())
            .collect()
    }
}

fn layer(name: &str) -> Value {
    let path = format!("roles/note.distil.v1.examples/ok/{name}.json");
    let example: Value =
        serde_json::from_slice(&std::fs::read(contracts().join(path)).unwrap()).unwrap();
    json!({"kind":"note.distil","to":{"kind":"control","name":"desk"},"body":example["body"]})
}

/// Two builds of one idle implementor: the answer of one starts no turn that
/// changes the tree under the other. Both answered, each has its turn, and
/// the work queued before them comes last (item 1).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_worker_runs_only_once_every_build_it_awaits_is_answered() {
    let mut w = W::new().await;
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    // Written while no bridge runs: the next one reads both as it takes the
    // worker, and not from a watch that a note can overtake.
    running.stop().await.unwrap();
    w.amend(PLAYED_HOST, DOC, |d| {
        d["asks"] = json!([build(ASK), build(OTHER)])
    })
    .await;
    let running = w.start().await;
    let work = w.assign("work").await;
    let one = w.built(&worker("impl"), "one", ASK).await;
    w.taken("one").await;
    // Loop steps past the one that took it.
    w.bind("impl", 1).await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("turn").is_none());
    assert_eq!(doc["asks"].as_array().unwrap().len(), 2);
    let two = w.built(&worker("impl"), "two", OTHER).await;
    for place in [&one, &two, &work] {
        w.h.ack(place).await;
    }
    assert_eq!(
        notes_of(&w.roles.runs()),
        [json!("one"), json!("two"), json!("work")]
    );
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

/// The bridge stops between the end of the answer's note and the write that
/// ends its ask, and the hub lets the note go. The turn's reservation says
/// what it answered, to a restart and to a bind over it (item 2).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_ask_ends_with_its_admitted_answer_though_the_note_is_gone() {
    for displaced in [false, true] {
        let mut w = W::new().await;
        // A writer's turn with no round end would owe one, which runs alone after it.
        w.roles.answers(wrote(H1));
        let running = w.start().await;
        w.bind("impl", 1).await;
        w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
            .await;
        let starts = w.h.p.hub.gate(&format!("put:{DOC}"));
        w.built(&worker("impl"), "built", ASK).await;
        starts.reached().await;
        let settles = w.h.p.hub.gate(&format!("put:{DOC}"));
        starts.open();
        settles.reached().await;
        running.stop().await.unwrap();
        settles.open();
        let doc = w.h.doc(DOC).await;
        assert_eq!(doc["turn"]["answers"], json!([ASK]));
        assert_eq!(doc["asks"][0]["id"], ASK);
        let (running, theirs) = if displaced {
            let (second, theirs) = w.second_on(vec!["built"]).await;
            let mut over = there("impl", 2);
            over["over"] = json!(true);
            let reply = w.ask(over).await;
            assert_eq!(reply["state"], "done", "{reply}");
            (second, Some(theirs))
        } else {
            let hub = Lossy::new(&w, PLAYED_HOST, vec!["built"]);
            (w.start_on(hub, w.h.opts.clone()).await, None)
        };
        let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
        assert_eq!(doc["asks"], json!([]), "displaced: {displaced}");
        // Nothing holds the tree: the next work runs.
        let next = w.assign("next").await;
        w.h.ack(&next).await;
        let runs = theirs.as_ref().unwrap_or(&w.roles).runs();
        assert_eq!(notes_of(&runs), [json!("next")]);
        running.stop().await.unwrap();
        w.check();
    }
}

/// The forge refuses every path that a writer left: its round end commits
/// nothing, and the head that the repair starts at is the one the forge had
/// before. The repair is accepted, the debt stays owed there, and the
/// repair's push covers it (item 3).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_repair_of_refused_paths_alone_starts_at_the_head_before_them() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let left = json!({"head":"START_HEAD","pushed":false,"refusal":"hook declined","commits":[]});
    w.roles.answer(
        2,
        failed(json!({"round_end":left,
            "run":{"session":"model-a-[impl-demo#12]","result_ok":true}})),
    );
    let mut alone = left.clone();
    alone["turn"] = json!("OWED_ID");
    alone["head"] = json!(H1);
    w.roles.answer(3, failed(json!({"owed_end":alone})));
    let mut repair = wrote(H2);
    repair["owed_end"] = paid(H1, false);
    repair["owed_end"]["commits"] = json!([]);
    w.roles.answer(4, repair);
    w.roles.hold(4);
    w.roles.pipes_reply(4);
    w.assign("owing").await;
    w.until(DOC, |d| d["turns"][2]["published"] == true).await;
    let next = w.assign("repair").await;
    let doc = w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
    let owing = &doc["turns"][1];
    assert_eq!(owing["body"]["start_head"], H1);
    assert!(owing["owed"].is_object() && owing["owed"].get("done").is_none());
    // That the forge has the head is no word on the paths left in the tree.
    assert_eq!(doc["turn"]["proved"], false);
    assert_eq!(doc["turn"]["start"]["start_head"], H1);
    assert!(w.turns("round-end-done").is_empty());
    let turn = doc["turn"]["id"].clone();
    w.h.until(|hub| {
        messages(hub, "evt.bridge.turn")
            .iter()
            .any(|t| t.body["id"] == turn)
    })
    .await;
    assert!(w.roles.replied(&w.h.p.hub, 4).await["accepted"].is_object());
    w.end_turn(&turn).await;
    w.h.ack(&next).await;
    let done = w.turns("round-end-done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].body["from_turn"], owing["id"]);
    assert_eq!(done[0].body["end_head"], H1);
    running.stop().await.unwrap();
    w.check();
}

/// A close that fails before it acts, its preparation's exchange lost on
/// either side of the save, has not closed. It runs again with the handoff
/// kept, and each layer goes once (item 4).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_close_that_fails_before_it_acts_runs_again() {
    for saved in [false, true] {
        let mut w = W::new().await;
        let running = w.start().await;
        w.bind("impl", 1).await;
        let first = w.assign("first").await;
        w.h.ack(&first).await;
        w.roles
            .answers(json!({"outcome":"clean","place_removed":true,
                "messages":[layer("project"),layer("role")]}));
        if saved {
            w.h.p.hub.cut("evt.bridge.turn", 0);
        } else {
            // The start's write goes, and the save's does not.
            w.h.p.hub.cut(DOC, 1);
        }
        let landed = w
            .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
            .await;
        w.h.ack(&landed).await;
        let doc = w.until(DOC, |d| d["closing"].is_object()).await;
        let end = &doc["turns"][1];
        assert_eq!(end["body"]["outcome"], "prep-failed", "{end:#}");
        assert_eq!(end["prepared"] == true, saved, "{end:#}");
        assert!(w.roles.reply(2)["error"].is_string());
        assert!(doc.get("ended").is_none() && doc["handoff"].is_object());
        assert_eq!(w.h.doc(HANDOFF).await["role"]["head"], H1);
        assert!(w.layers().is_empty());
        w.beats(1).await;
        w.until(DOC, |d| d.get("cleared_by").is_some()).await;
        assert_eq!(w.layers(), [json!("project"), json!("role")]);
        running.stop().await.unwrap();
        w.check();
    }
}

/// A displaced note's copy at the old host is acknowledged whichever read of
/// the seat fails there while its command is out (item 6).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_note_is_acknowledged_by_both_hosts_through_a_lost_look_at_its_end() {
    displaced_through_each_lost_read(DOC, true).await;
}

/// The same while its start is under way, after the note's end is written.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_note_is_acknowledged_by_both_hosts_through_a_lost_look_at_its_start() {
    displaced_through_each_lost_read(DOC, false).await;
}

/// The same where the read of the note's own document fails.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_note_is_acknowledged_by_both_hosts_through_a_lost_look_at_the_note() {
    displaced_through_each_lost_read("doc.bridge.note.moved", false).await;
}

/// Lose the old host's first read of `name` after the bind, then in a new
/// run its second, until a run has no such read left.
async fn displaced_through_each_lost_read(name: &str, runs: bool) {
    for after in 0.. {
        let mut w = W::new().await;
        w.roles.answers(quiet());
        let hub = Lossy::new(&w, PLAYED_HOST, vec![]);
        let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
        let (second, _theirs) = w.second().await;
        w.bind("impl", 1).await;
        let mut over = there("impl", 2);
        over["over"] = json!(true);
        // Its command is out, or its start is held at the write that ends
        // its ask, after the note's end.
        w.roles.hold(1);
        w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
            .await;
        let writes = [(); 2].map(|()| w.h.p.hub.gate(&format!("put:{DOC}")));
        let place = w.built(&worker("impl"), "moved", ASK).await;
        writes[0].reached().await;
        writes[0].open();
        writes[1].reached().await;
        if runs {
            writes[1].open();
            w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
        }
        hub.lose(name, after);
        let reply = w.ask(over).await;
        assert_eq!(reply["state"], "done", "{reply}");
        writes[1].open();
        w.until(DOC, |d| d["turns"][0]["published"] == true).await;
        // A lost read sets the seat aside until the next beat, and only this
        // test steps the clock: a beat before the read retries nothing (#3342).
        // The old host's command can end, and look, after the other host has
        // published.
        tokio::select! {
            () = hub.made() => {}
            () = w.acked_by(&place, 2) => {}
        }
        w.beats(3).await;
        w.acked_by(&place, 2).await;
        running.stop().await.unwrap();
        second.stop().await.unwrap();
        w.check();
        if !hub.lost() {
            assert!(after > 0, "no read of {name} failed");
            return;
        }
    }
}

/// The order that hung (#3342): the other host ends the turn and takes its
/// copy first, and only then does the old host's look fail. The old host's
/// next beat looks again, and its copy is acknowledged.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_look_that_fails_after_the_other_host_ended_the_turn_is_taken_again_at_a_beat() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let hub = Lossy::new(&w, PLAYED_HOST, vec![]);
    let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
    let (second, _theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    let place = w.assign("moved").await;
    w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
    hub.open.send_replace(false);
    hub.lose(DOC, 0);
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    assert_eq!(w.ask(over).await["state"], "done");
    hub.made().await;
    w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    w.acked_by(&place, 1).await;
    hub.open.send_replace(true);
    w.beats(1).await;
    w.acked_by(&place, 2).await;
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// The workers' rules under a hold of the whole host.
fn all_held() -> Value {
    let mut all = hold();
    all.as_object_mut().unwrap().remove("seats");
    let mut rules = worker_rules();
    rules["dispatch_hold"] = json!({"holds":[all]});
    rules
}

/// How often the implementor has said that it is held with two notes.
fn held_with_two(hub: &MemoryHub) -> usize {
    let seat = json!(worker("impl"));
    let seats = messages(hub, "evt.bridge.seat");
    let both = seats
        .iter()
        .filter(|m| m.body["seat"] == seat && m.body["held"]["queued"] == 2);
    both.count()
}

/// A worker is set aside with a note that the hub has dropped, while an older reader's
/// note is still to come. The dropped one is not in the count of the inbox that is
/// opened again, so it does not stand for the other: that one keeps its place (#3539).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_dropped_note_hides_no_other_that_is_still_to_come() {
    use futures::StreamExt;
    use sha2::{Digest, Sha256};
    let mut w = W::new().await;
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    running.stop().await.unwrap();
    w.h.change(all_held()).await;
    let kept = w.assign("kept").await;
    let late = w.assign("late").await;
    // The stopped bridge's inbox had both. One comes at once, the other after more
    // than three beats.
    let reader = w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}"));
    let durable = format!("seat-{:x}", Sha256::digest("worker.impl.demo.12"));
    let mut inbox = reader.note_inbox(&durable, &worker("impl")).await.unwrap();
    let one = inbox.deliveries.next().await.unwrap().unwrap();
    let two = inbox.deliveries.next().await.unwrap().unwrap();
    assert_eq!((one.place(), two.place()), (&kept, &late));
    one.nak(std::time::Duration::ZERO).await.unwrap();
    two.nak(std::time::Duration::from_secs(120)).await.unwrap();
    drop(inbox);
    let new = w.assign("new").await;

    let hub = Lossy::new(&w, PLAYED_HOST, vec![]);
    let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
    w.h.p.hub.until(|hub| held_with_two(hub) > 0).await;
    w.h.p.hub.remove(&kept);
    let before = held_with_two(&w.h.p.hub);
    hub.lose("doc.bridge.note.kept", 0);
    w.beats(1).await;
    hub.made().await;
    w.beats(1).await;
    w.h.p.hub.until(|hub| held_with_two(hub) > before).await;
    w.h.change(worker_rules()).await;
    // Loop steps past the end of the hold.
    w.bind("review", 1).await;
    w.beats(1).await;
    assert!(w.roles.runs().is_empty());
    w.beats(1).await;
    for place in [&kept, &late, &new] {
        w.acked_by(place, 1).await;
    }
    assert_eq!(notes_of(&w.roles.runs()), ["kept", "late", "new"]);
    running.stop().await.unwrap();
    w.check();
}

/// The hub has dropped a note that waits at a held worker, and then a read of the
/// note's document fails: at a beat, and as its turn is admitted. The worker keeps
/// the note through both, and each note has its turn, in order (#3539).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_worker_set_aside_keeps_the_notes_that_the_hub_dropped() {
    const NOTE: &str = "doc.bridge.note.kept";
    let mut w = W::new().await;
    // A writer's turn with no round end would owe one, which runs alone in between.
    w.roles.answers(wrote(H1));
    let hub = Lossy::new(&w, PLAYED_HOST, vec![]);
    let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
    w.bind("impl", 1).await;
    w.h.change(all_held()).await;
    let kept = w.assign("kept").await;
    let later = w.assign("later").await;
    w.h.p.hub.until(|hub| held_with_two(hub) > 0).await;
    w.h.p.hub.remove(&kept);

    let before = held_with_two(&w.h.p.hub);
    hub.lose(NOTE, 0);
    w.beats(1).await;
    hub.made().await;
    w.beats(1).await;
    // It says so again once its inbox is open again.
    w.h.p.hub.until(|hub| held_with_two(hub) > before).await;
    hub.made.send_replace(false);
    hub.lose(NOTE, 0);
    w.h.change(worker_rules()).await;
    hub.made().await;
    w.beats(2).await;
    for place in [&kept, &later] {
        w.acked_by(place, 1).await;
        // The host's late inbox ends its own copy, and nobody returned one.
        let events = w.h.p.hub.events(place);
        let returned = events.iter().any(|e| matches!(e, Ev::Nak(_)));
        assert!(!returned, "{events:?}");
    }
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["kept", "later"]);
    assert_eq!(runs[0]["notes"][0]["note"]["body"], json!({"text":"work"}));
    running.stop().await.unwrap();
    w.check();
}

/// A hub fault after a chore is that seat's alone. The loop of them all goes
/// on, and the chore comes again after a beat (#3342). Here the cleared
/// topic's removal from its seat's list fails.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_fault_after_a_chore_leaves_the_loop_running_and_is_made_good_at_a_beat() {
    let mut w = W::new().await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}}));
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    w.h.p.hub.cut(SEAT, 0);
    let note = Draft::new("note.landed", json!({"text":"Landed"}))
        .id("landed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let landed = coordinator.send_note("desk", note).await.unwrap().place;
    w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    // Answered by a loop that still runs, after it took the chore's end.
    w.bind("review", 1).await;
    assert_eq!(w.h.record().await["topics"].as_array().unwrap().len(), 1);
    w.beats(1).await;
    w.until(SEAT, |d| d["topics"] == json!([])).await;
    w.h.ack(&landed).await;
    running.stop().await.unwrap();
    w.check();
}

/// A debt paid and not yet stated so keeps the tree: another worker starts
/// only once the done is on the hub, and it is paid once (item 7).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_tree_is_kept_until_the_done_of_its_debt_is_out() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.bind("review", 1).await;
    w.roles.answer(1, refused(H1));
    w.roles.answer(2, alone(H1));
    w.roles.answers(quiet());
    w.roles.hold(2);
    w.assign("owing").await;
    let doc = w.until(DOC, |d| d["turn"].get("owed").is_some()).await;
    let review = w
        .note("review", "look", "note.review", json!({"text":"look"}))
        .await;
    w.taken("look").await;
    w.h.p.hub.cut("evt.bridge.turn", 0);
    w.end_turn(&doc["turn"]["id"]).await;
    w.until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == false)
        .await;
    running.stop().await.unwrap();
    // The next bridge's first publication of it fails too.
    w.h.p.hub.cut("evt.bridge.turn", 0);
    let running = w.start().await;
    w.taken("look").await;
    w.bind("review", 1).await;
    w.bind("review", 1).await;
    assert!(w.turns("round-end-done").is_empty());
    assert_eq!(w.roles.runs().len(), 2);
    let reviewer = w.h.doc("doc.bridge.seat.worker.review.demo.12").await;
    assert!(reviewer.get("turn").is_none(), "{reviewer:#}");
    w.beats(1).await;
    w.h.ack(&review).await;
    let done = w.turns("round-end-done");
    assert_eq!(done.len(), 1);
    let started = w.turns("started").pop().unwrap();
    assert_eq!(started.body["seat"], json!(worker("review")));
    assert!(done[0].place.seq < started.place.seq);
    assert_eq!(
        notes_of(&w.roles.runs()),
        [json!("owing"), Value::Null, json!("look")]
    );
    running.stop().await.unwrap();
    w.check();
}

/// A result that only holds messages is an effect too: without a preparation
/// none goes out, an implementor's done or a close's layers, and the close
/// comes again (item 9).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn messages_alone_of_an_unprepared_turn_are_not_sent() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let mut says = quiet();
    says["messages"] = json!([{"kind":"evt.roles.done","body":{"text":"done"}}]);
    w.roles.answer(1, says);
    w.roles.stops(1);
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let end = &w.turns("failed")[0].body;
    assert_eq!(end["error"], "the turn acted without preparing");
    assert!(w.h.events("evt.roles.done").is_empty());
    let closes = json!({"outcome":"clean","place_removed":true,"messages":[layer("project")]});
    w.roles.answers(closes);
    w.roles.stops(2);
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.h.ack(&landed).await;
    let doc = w.until(DOC, |d| d["closing"].is_object()).await;
    assert!(doc.get("ended").is_none());
    assert!(w.layers().is_empty());
    w.beats(1).await;
    w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.layers(), [json!("project")]);
    running.stop().await.unwrap();
    w.check();
}

/// A turn that prepared nothing states no handoff and no layers of its own.
/// The run alone of a debt has a handoff, and keeps it beside a message that
/// it may not send.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_unprepared_turn_hands_over_only_the_debt_that_it_recovered() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let handoff = json!({"role":{"turn":"TURN_ID","head":H1,"commits":[H1],"asked":[]}});
    let mut states = quiet();
    states["handoff"] = handoff.clone();
    states["layers"] = json!({"core":H1,"project":H2,"role":H3});
    w.roles.answer(1, states);
    w.roles.stops(1);
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("handoff").is_none(), "{doc:#}");
    assert!(doc["bindings"][0].get("layers").is_none(), "{doc:#}");

    w.roles.answer(2, refused(H1));
    let mut pays = alone(H1);
    pays["handoff"] = handoff;
    pays["messages"] = json!([{"kind":"evt.roles.done","body":{"text":"done"}}]);
    w.roles.answer(3, pays);
    w.assign("owing").await;
    let doc = w.until(DOC, |d| d["turns"][2]["published"] == true).await;
    let run = &doc["turns"][2]["body"];
    assert_eq!(run["error"], "the turn acted without preparing");
    assert_eq!(doc["turns"][1]["owed"]["done"]["body"]["end_head"], H1);
    assert_eq!(doc["handoff"]["turn"], run["id"]);
    assert_eq!(w.h.doc(HANDOFF).await["role"]["head"], H1);
    assert!(w.h.events("evt.roles.done").is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// A turn that prepared to run no model and says that one ran is a crash. It
/// proves no binding and keeps no session (item 9).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_model_that_was_not_prepared_proves_no_binding() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let path = contracts().join("roles/note.test.v1.examples/ok/ready-pass.json");
    let pass: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut ran = with_usage(H1);
    ran.as_object_mut().unwrap().remove("round_end");
    w.roles.answer(1, ran);
    let note = Draft::new("note.test", pass["body"].clone())
        .id("pass")
        .about(demo());
    let tester = w.h.p.connect("tester");
    let sent = tester.send_note_to(&worker("impl"), note).await.unwrap();
    w.h.ack(&sent.place).await;
    assert!(w.roles.reply(1)["accepted"].is_object());
    let end = &w.turns("failed")[0].body;
    assert_eq!(
        end["error"],
        "the turn ran a model that it had not prepared"
    );
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["bindings"][0]["proven"], false);
    assert!(doc["bindings"][0].get("session").is_none());
    assert!(w.h.events("evt.roles.run").is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// The first writer states what the task was carried from, though the bind
/// that said so never ran a turn and a later one repeats none of it, or the
/// head alone (item 12).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_rebind_before_the_first_writer_keeps_what_was_carried() {
    for repeats in [false, true] {
        let mut w = W::new().await;
        let running = w.start().await;
        let mut carries = here("impl", 1);
        carries["carried"] = json!(H0);
        carries["wrote"] = json!(["claude", "kimi"]);
        assert_eq!(w.ask(carries).await["state"], "done");
        w.roles.stops(1);
        w.roles.answer(
            1,
            json!({"outcome":"cannot-start","why":"no login","messages":[]}),
        );
        let first = w.assign("first").await;
        w.h.ack(&first).await;
        let mut again = here("impl", 2);
        if repeats {
            again["carried"] = json!(H0);
        }
        assert_eq!(w.ask(again).await["state"], "done");
        let doc = w.h.doc(DOC).await;
        assert_eq!(doc["bindings"][0]["void"], true);
        assert_eq!(doc["bindings"][1].get("carried").is_some(), repeats);
        assert!(doc["bindings"][1].get("wrote").is_none());
        for (note, head) in [("second", H1), ("third", H2)] {
            w.roles.answers(wrote(head));
            let place = w.assign(note).await;
            w.h.ack(&place).await;
        }
        let started = w.turns("started");
        let writers: Vec<_> = started
            .iter()
            .filter(|t| t.body["can_write"] == true)
            .collect();
        assert_eq!(writers.len(), 2);
        assert_eq!(writers[0].body["binding"], 2);
        assert_eq!(writers[0].body["carried"], H0);
        assert_eq!(writers[0].body["wrote"], json!(["claude", "kimi"]));
        assert!(writers[1].body.get("carried").is_none() && writers[1].body.get("wrote").is_none());
        running.stop().await.unwrap();
        w.check();
    }
}

/// The figures of the host file hold from the next beat, without a restart,
/// and one that is not valid leaves the last good ones in force.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_changed_figure_holds_from_the_next_beat_and_a_bad_one_does_not() {
    let mut w = W::new().await;
    let file = w.h.opts.data_dir.join("host.toml");
    let text = |tuning: &str| {
        let o = &w.h.opts;
        format!(
            "[bridge]\nhost='{}'\nroles='{}'\ndata_dir='{}'\n\
            [bridge.adaptors]\ncodex='{}'\n[bridge.tuning]\n{tuning}\n",
            o.host,
            o.roles.display(),
            o.data_dir.display(),
            w.adaptor.program().display()
        )
    };
    std::fs::write(&file, text("close_again_s=3600")).unwrap();
    let mut read = Options::load_from(&file).unwrap();
    read.tree = w.h.opts.tree.clone();
    let running = w.start_as(read).await;
    w.bind("impl", 1).await;
    let busy = json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]});
    w.roles.answers(busy);
    w.note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    w.until(DOC, |d| d["closing"].is_object()).await;
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);
    std::fs::write(&file, text("close_again_s=0")).unwrap();
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    std::fs::write(&file, text("close_again_s=60")).unwrap();
    w.beats(1).await;
    w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.roles.runs().len(), 2);
    running.stop().await.unwrap();
    w.check();
}

/// Notes that wait for one build of their topic wait for one reason, which a pass over
/// them finds once: each note more costs no read of the topic of its own.
#[tokio::test(start_paused = true)]
async fn the_waiting_notes_of_one_topic_cost_one_look_at_it() {
    const MANY: usize = 1000;
    let mut reads = Vec::new();
    for notes in [1, 6] {
        let mut w = W::new().await;
        let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
        let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
        let own = json!({"seat":{"kind":"control","name":"desk"},"asks":[],"topics":[topic]});
        bridge.doc_create(SEAT, own).await.unwrap();
        let waits = json!({"seat":topic,"repo":"demo","issue":12,"bindings":[],"turns":[],
            "asks":[build(ASK)]});
        bridge.doc_create(TOPIC, waits).await.unwrap();
        let hub = Lossy::new(&w, PLAYED_HOST, Vec::new());
        let running = w.start_on(hub.clone(), w.h.opts.clone()).await;
        for n in 0..notes {
            let id = format!("held-{n}");
            w.h.send_task(&id).await;
            w.taken(&id).await;
        }
        w.beats(1).await;
        hub.lose(TOPIC, MANY);
        w.beats(3).await;
        reads.push(MANY - hub.left());
        assert!(w.roles.runs().is_empty());
        running.stop().await.unwrap();
        w.check();
    }
    let [one, six] = reads[..] else { panic!() };
    // A beat may fall on either side of the count, but no note adds a look.
    assert!(one > 0 && six < 2 * one, "{reads:?}");
}
