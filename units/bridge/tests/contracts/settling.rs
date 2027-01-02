//! What a worker's note, its asks and its debts come to through a fault, a
//! restart or a bind (review 12494).
use super::*;
use hgl_ai_kit::hub::{self, KeyPart, NoteInbox, Revision, Revisions, SendReceipt};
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
    fn over(hub: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            gone: Vec::new(),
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
    async fn answer_once(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.hub.answer_once(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn note_inbox(&self, durable: &str, seat: &Seat) -> hub::Result<NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }
    async fn expiring_note_inbox(
        &self,
        durable: &str,
        seat: &Seat,
        idle: std::time::Duration,
    ) -> hub::Result<NoteInbox> {
        self.hub.expiring_note_inbox(durable, seat, idle).await
    }

    async fn expiring_control_inbox(
        &self,
        durable: &str,
        name: &str,
        idle: std::time::Duration,
    ) -> hub::Result<NoteInbox> {
        self.hub.expiring_control_inbox(durable, name, idle).await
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
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> hub::Result<KeyPart> {
        self.hub.doc_keys_from(prefix, from).await
    }
}

#[tokio::test(start_paused = true)]
async fn lossy_forwards_answer_once_and_doc_keys_from() {
    crate::outage::check_forwarded_once_and_paging(|inner| Lossy::over(inner)).await;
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
        opts.played_command = roles.plays();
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

crate::integration_items!("tests_contracts_settling.rs");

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
