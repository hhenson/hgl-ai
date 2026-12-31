//! The stage `instead`: an event waits for the deputy, on the played clock, and nothing
//! that the deputy does or leaves undone keeps it from the owner.

use super::{
    stalls::with_long_tasks,
    wakes::{BACK, notes_of},
    *,
};
use hgl_ai_notifier::{schema, stall, wake};

const TITLE: &str = "bridge a1b2c3d4e5f6 rolled back on host-a: health";
const HARMLESS: &str = "It is harmless. You need do nothing.";
const ITEM: &str = "doc.notifier.item.e1";

fn message(note: &str) -> Value {
    json!({ "type": "message", "text": HARMLESS, "note": note })
}

impl Fleet {
    /// A roll-back waits for ten minutes, and its events are gathered for five.
    async fn holding() -> Self {
        let row = json!({ "event": BACK, "stage": "instead", "minutes": 10, "per_day": 10 });
        Fleet::waking(json!([row]), 5).await
    }

    /// The event `e1` waits, and five minutes later its note is out: the note's id.
    async fn held(&self, up: &mut Up) -> String {
        self.rolled_back("e1", "bridge").await;
        assert_eq!(handled(up, "e1").await, Handled::Done);
        self.after(300);
        let id = self.noted(1).await[0].env.id.clone();
        self.counted("20261218", 1).await;
        self.once(ITEM, |v| v["wake"] == id).await;
        id
    }

    /// A control seat writes in a thread, and the unit has read it.
    async fn says(&self, up: &mut Up, seat: &str, id: &str, body: Value) {
        let about = About {
            ask: Some("c-00000001".into()),
            ..About::default()
        };
        let draft = Draft::new("evt.roles.question", body).id(id);
        let draft = draft.about(about).from_seat(seat, seat);
        let bridge = self.bus.connect("bridge.host-a");
        bridge.publish(draft).await.unwrap();
        assert_eq!(handled(up, id).await, Handled::Done);
    }

    /// Nothing else is due: the next that a channel gets are two new events. The sender takes
    /// an item that is due before the first of them, or, where it was tried, the second.
    async fn quiet(&mut self) {
        for _ in 0..2 {
            let id = format!("probe-{}", self.bus.stored().len());
            self.decision(&id, "escalate", &id).await;
            let sent = self.attempts.recv().await.unwrap();
            assert_eq!(sent.title, format!("demo#12 needs a decision: {id}"));
            self.settled(&id, "sent", "").await;
        }
        assert!(self.attempts.try_recv().is_err());
    }
}

/// The deputy calls it harmless, and the owner still has the event under that.
#[tokio::test]
async fn the_deputys_message_goes_out_with_the_event_under_it() {
    let mut fleet = Fleet::holding().await;
    let mut up = fleet.start().await;
    for id in ["e1", "e2"] {
        fleet.rolled_back(id, "bridge").await;
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert_eq!(fleet.item(id).await.unwrap()["next_at"], "20261218T001000Z");
    }
    let held = "no item waits; 2 held for the deputy's message";
    assert_eq!(fleet.check("delivery").await, (Level::Ok, held.into()));
    fleet.after(300);
    let notes = fleet.noted(1).await;
    assert_eq!(
        notes[0].body,
        json!({ "stage": "instead", "until": "20261218T001000Z", "more": 1,
            "event": { "kind": BACK, "id": "e1", "title": TITLE,
                "link": "https://console.example/" } })
    );
    assert!(schema::accepts("note.wake.v1", &notes[0].body));
    fleet.quiet().await;
    let note = &notes[0].env.id;
    fleet.says(&mut up, "deputy", "m-1", message(note)).await;
    for id in ["e1", "e2"] {
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(sent.headline(), TITLE);
        assert_eq!(sent.text(), format!("{HARMLESS}\n\n{TITLE}"));
        assert_eq!(sent.link, "https://console.example/");
        let item = fleet.settled(id, "sent", "").await;
        assert_eq!(item["said"], json!({ "id": "m-1", "text": HARMLESS }));
        assert_eq!(item["wake"], json!(note));
        assert_eq!(item["sent_at"], "20261218T000500Z");
        assert!(schema::accepts("doc.notifier.item.v1", &item));
    }
    // What the deputy says after that is in the thread only, and the time sends nothing more.
    fleet.says(&mut up, "deputy", "m-2", message(note)).await;
    fleet.after(600);
    fleet.quiet().await;
    let line = "evt.deploy.rolled_back (instead): 1 today, 1 in 7 days, \
                1 of at most 10 notes today";
    assert_eq!(fleet.check("wakes").await, (Level::Ok, line.into()));
}

/// No message, as after a dead turn or with a full account, and each that does not count.
#[tokio::test]
async fn nothing_that_the_deputy_does_cancels_an_event() {
    let with = |field: &'static str, value: Value| {
        move |note: &str| {
            let mut body = message(note);
            body[field] = value.clone();
            body
        }
    };
    type Body = Box<dyn Fn(&str) -> Value>;
    let cases: Vec<(&str, Option<Body>)> = vec![
        ("deputy", None),
        ("deputy", Some(Box::new(with("thread_only", json!(true))))),
        (
            "deputy",
            Some(Box::new(with("note", json!("another-wake")))),
        ),
        ("deputy", Some(Box::new(with("text", json!(" \n "))))),
        ("deputy", Some(Box::new(with("type", json!("withdraw"))))),
        (
            "deputy",
            Some(Box::new(
                |_: &str| json!({ "type": "message", "text": HARMLESS }),
            )),
        ),
        ("seat-ctl", Some(Box::new(message))),
    ];
    for (n, (seat, body)) in cases.into_iter().enumerate() {
        let mut fleet = Fleet::holding().await;
        let mut up = fleet.start().await;
        let note = fleet.held(&mut up).await;
        if let Some(body) = body {
            fleet.says(&mut up, seat, "m-1", body(&note)).await;
        }
        fleet.after(299);
        fleet.quiet().await;
        fleet.after(1);
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!((sent.title.as_str(), sent.said), (TITLE, None), "case {n}");
        let item = fleet.settled("e1", "sent", "").await;
        assert_eq!(item.get("said"), None, "case {n}");
        assert_eq!(item["sent_at"], "20261218T001000Z", "case {n}");
    }
}

/// Whatever the row says. The deputy still looks at it, and is told that nothing waits.
#[tokio::test]
async fn a_p1_never_waits() {
    let kind = "evt.roles.question";
    let row = json!({ "event": kind, "stage": "instead", "minutes": 10, "per_day": 10 });
    let mut fleet = Fleet::waking(json!([row]), 0).await;
    let urgent = json!([{ "event": kind }, { "event": "evt.coordinator.decision" }]);
    fleet.rule("urgent", urgent).await;
    let mut up = fleet.start().await;
    let p1 = ask("p1", "Now");
    fleet.question("ask-1", "q-00000001", p1).await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p1 question: Now");
    let notes = fleet.noted(1).await;
    assert_eq!(notes[0].body["stage"], "beside");
    assert_eq!(notes[0].body.get("until"), None);
    let p2 = ask("p2", "Later");
    fleet.question("ask-2", "q-00000002", p2).await;
    assert_eq!(handled(&mut up, "ask-2").await, Handled::Done);
    fleet.quiet().await;
    let item = fleet.item("ask-2").await.unwrap();
    assert_eq!(item["next_at"], "20261218T001000Z");
}

#[tokio::test]
async fn an_event_waits_on_after_a_restart_before_its_time() {
    for answered in [true, false] {
        let mut fleet = Fleet::holding().await;
        let mut up = fleet.start().await;
        let note = fleet.held(&mut up).await;
        up.stop().await;
        fleet.after(100);
        let mut up = fleet.start().await;
        let held = "no item waits; 1 held for the deputy's message";
        assert_eq!(fleet.check("delivery").await, (Level::Ok, held.into()));
        fleet.quiet().await;
        if answered {
            fleet.says(&mut up, "deputy", "m-1", message(&note)).await;
        } else {
            fleet.after(200);
        }
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(sent.title, TITLE);
        assert_eq!(sent.said.is_some(), answered);
        fleet.settled("e1", "sent", "").await;
        fleet.quiet().await;
        assert_eq!(notes_of(&fleet.bus).len(), 1);
    }
}

#[tokio::test]
async fn an_event_goes_at_a_start_after_its_time() {
    let mut fleet = Fleet::holding().await;
    let mut up = fleet.start().await;
    let note = fleet.held(&mut up).await;
    up.stop().await;
    fleet.after(301);
    let mut up = fleet.start().await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!((sent.title.as_str(), sent.said), (TITLE, None));
    fleet.settled("e1", "sent", "").await;
    fleet.says(&mut up, "deputy", "m-1", message(&note)).await;
    fleet.quiet().await;
    assert_eq!(fleet.item("e1").await.unwrap().get("said"), None);
}

/// Its time came while no channel took it: a message then is too late.
#[tokio::test]
async fn a_message_after_the_time_joins_no_later_attempt() {
    let mut fleet = Fleet::holding().await;
    fleet.script.answers.lock().unwrap().push_back(Some("down"));
    let mut up = fleet.start().await;
    let note = fleet.held(&mut up).await;
    fleet.after(300);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("e1", "unsent", "down").await;
    assert_eq!(fleet.check("delivery").await.0, Level::Warn);
    fleet.says(&mut up, "deputy", "m-1", message(&note)).await;
    fleet.quiet().await;
    fleet.after(30);
    assert_eq!(fleet.attempts.recv().await.unwrap().said, None);
    let item = fleet.settled("e1", "sent", "").await;
    assert_eq!(item.get("said"), None);
}

#[tokio::test]
async fn a_message_that_no_channel_took_is_tried_again_with_its_event() {
    let mut fleet = Fleet::holding().await;
    fleet.script.answers.lock().unwrap().push_back(Some("down"));
    let mut up = fleet.start().await;
    let note = fleet.held(&mut up).await;
    fleet.says(&mut up, "deputy", "m-1", message(&note)).await;
    let first = fleet.attempts.recv().await.unwrap();
    assert_eq!(first.said.as_deref(), Some(HARMLESS));
    fleet.settled("e1", "unsent", "down").await;
    fleet.after(30);
    assert_eq!(fleet.attempts.recv().await.unwrap(), first);
    let item = fleet.settled("e1", "sent", "").await;
    assert_eq!(item["said"]["id"], "m-1");
}

/// It comes while a channel has the event: the record says what went out.
#[tokio::test]
async fn a_message_as_the_event_goes_out_is_not_recorded_as_sent() {
    let mut fleet = Fleet::holding().await;
    let mut up = fleet.start().await;
    let note = fleet.held(&mut up).await;
    let recording = fleet.bus.gate(&format!("put:{ITEM}"));
    fleet.after(300);
    assert_eq!(fleet.attempts.recv().await.unwrap().said, None);
    recording.reached().await;
    fleet.says(&mut up, "deputy", "m-1", message(&note)).await;
    recording.open();
    let item = fleet.settled("e1", "sent", "").await;
    assert_eq!(item.get("said"), None);
    fleet.quiet().await;
}

/// The hub goes away as the wait is recorded: the event goes out at once, and once.
#[tokio::test]
async fn an_event_whose_wait_is_not_recorded_goes_at_once() {
    let mut fleet = Fleet::holding().await;
    let mut up = fleet.start().await;
    fleet.bus.cut(wake::RECORD, 0);
    fleet.rolled_back("e1", "bridge").await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!((sent.title.as_str(), sent.said), (TITLE, None));
    stuck(&mut up, "e1").await;
    fleet.settled("e1", "sent", "").await;
    fleet.after(30);
    assert_eq!(fleet.counted("20261218", 0).await, [1, 1, 0]);
    // The deputy is not told that the owner waits.
    fleet.after(270);
    let notes = fleet.noted(1).await;
    assert_eq!(notes[0].body["stage"], "beside");
    assert_eq!(notes[0].body.get("until"), None);
    fleet.after(600);
    fleet.quiet().await;
}

#[tokio::test]
async fn past_the_limit_of_a_day_an_event_does_not_wait() {
    let row = json!({ "event": BACK, "stage": "instead", "minutes": 10, "per_day": 1 });
    let mut fleet = Fleet::waking(json!([row]), 5).await;
    let mut up = fleet.start().await;
    for (id, unit) in [("e1", "bridge"), ("e2", "lander")] {
        fleet.rolled_back(id, unit).await;
        assert_eq!(handled(&mut up, id).await, Handled::Done);
    }
    let sent = fleet.attempts.recv().await.unwrap();
    assert!(sent.title.starts_with("lander "), "{}", sent.title);
    fleet.settled("e2", "sent", "").await;
    fleet.quiet().await;
    assert_eq!(fleet.item("e1").await.unwrap()["state"], "unsent");
}

/// The note goes before the events are all gathered, so that the deputy has time. One that
/// comes after it is of the same wake, and does not wait.
#[tokio::test]
async fn the_deputy_has_half_of_a_short_wait() {
    let row = json!({ "event": BACK, "stage": "instead", "minutes": 2, "per_day": 10 });
    let mut fleet = Fleet::waking(json!([row]), 5).await;
    let mut up = fleet.start().await;
    fleet.rolled_back("e1", "bridge").await;
    assert_eq!(handled(&mut up, "e1").await, Handled::Done);
    fleet.after(60);
    let notes = fleet.noted(1).await;
    assert_eq!(notes[0].body["until"], "20261218T000200Z");
    fleet.quiet().await;
    fleet.after(30);
    fleet.rolled_back("e2", "bridge").await;
    assert_eq!(fleet.attempts.recv().await.unwrap().title, TITLE);
    assert_eq!(handled(&mut up, "e2").await, Handled::Done);
    let named = |v: &Value| v["wake"] == notes[0].env.id && v["state"] == "sent";
    fleet.once("doc.notifier.item.e2", named).await;
    fleet.quiet().await;
    fleet.after(30);
    assert_eq!(fleet.attempts.recv().await.unwrap().said, None);
    fleet.settled("e1", "sent", "").await;
    fleet.after(180);
    fleet.quiet().await;
    assert_eq!(fleet.counted("20261218", 1).await, [1, 2, 1]);
    assert_eq!(notes_of(&fleet.bus).len(), 1);
}

/// A row makes each word to the owner urgent. What is for the thread alone and an answer to
/// a wake are still no news of their own, however late. An answer to the owner is.
#[tokio::test]
async fn what_the_deputy_says_of_a_wake_is_never_sent_alone() {
    let mut fleet = Fleet::holding().await;
    let urgent = json!([{ "event": BACK }, { "event": "evt.roles.question" },
        { "event": "evt.coordinator.decision" }]);
    fleet.rule("urgent", urgent).await;
    let mut up = fleet.start().await;
    let note = fleet.held(&mut up).await;
    for (id, note) in [("m-1", note.as_str()), ("m-2", "another-note")] {
        let mut body = message(note);
        body["thread_only"] = json!(true);
        fleet.says(&mut up, "deputy", id, body).await;
    }
    fleet.quiet().await;
    fleet.says(&mut up, "deputy", "m-3", message(&note)).await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!((sent.title.as_str(), sent.said.is_some()), (TITLE, true));
    fleet.settled("e1", "sent", "").await;
    fleet.says(&mut up, "deputy", "m-4", message(&note)).await;
    // Another wake ends the record of the first.
    fleet.after(600);
    fleet.rolled_back("e2", "lander").await;
    assert_eq!(handled(&mut up, "e2").await, Handled::Done);
    fleet.says(&mut up, "deputy", "m-5", message(&note)).await;
    fleet.quiet().await;
    for id in ["m-1", "m-2", "m-3", "m-4", "m-5"] {
        assert_eq!(fleet.item(id).await, None, "{id}");
    }
    // Nor where the deputy has another name since, or the record of wakes is lost.
    let aide = json!({ "name": "aide", "host": "host-a", "models": {}, "default": "quick" });
    fleet.rule("deputy", aide).await;
    fleet.says(&mut up, "deputy", "m-7", message(&note)).await;
    let hub = fleet.notifier();
    let at = hub.doc_get(wake::RECORD).await.unwrap().unwrap().revision;
    let lost = json!({ "days": 1 });
    hub.doc_update(wake::RECORD, lost, at).await.unwrap();
    fleet.says(&mut up, "deputy", "m-8", message(&note)).await;
    fleet.quiet().await;
    for id in ["m-7", "m-8"] {
        assert_eq!(fleet.item(id).await, None, "{id}");
    }
    let body = message("a-note-of-the-owner");
    fleet.says(&mut up, "deputy", "m-6", body).await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert!(sent.title.ends_with(HARMLESS), "{}", sent.title);
}

/// The contract lets a question carry the flag of a message. It is asked all the same.
#[tokio::test]
async fn a_p1_question_marked_for_the_thread_only_is_sent() {
    let mut fleet = Fleet::holding().await;
    let _up = fleet.start().await;
    let mut body = ask("p1", "Now");
    body["thread_only"] = json!(true);
    assert!(schema::accepts("evt.roles.question.v1", &body));
    fleet.question("ask-1", "q-00000001", body).await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p1 question: Now");
}

/// The record was full and dropped the wake while its event waited: an answer after a
/// restart still finds the event.
#[tokio::test]
async fn an_answer_finds_its_event_without_the_record() {
    let mut fleet = Fleet::holding().await;
    let mut up = fleet.start().await;
    let note = fleet.held(&mut up).await;
    up.stop().await;
    let hub = fleet.notifier();
    let mut doc = hub.doc_get(wake::RECORD).await.unwrap().unwrap();
    doc.value["open"] = json!([]);
    let written = hub.doc_update(wake::RECORD, doc.value, doc.revision).await;
    written.unwrap();
    let mut up = fleet.start().await;
    fleet.quiet().await;
    fleet.says(&mut up, "deputy", "m-1", message(&note)).await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.said.as_deref(), Some(HARMLESS));
    fleet.settled("e1", "sent", "").await;
    // Once its time is over, the next start has no more use for it.
    let waits = "doc.notifier.wake.";
    assert_eq!(hub.doc_keys(waits).await.unwrap().len(), 1);
    up.stop().await;
    fleet.after(300);
    let _up = fleet.start().await;
    assert!(hub.doc_keys(waits).await.unwrap().is_empty());
}

/// The note is out before the hub takes the item: the item still names it, also where the
/// unit stops between the two.
#[tokio::test]
async fn an_item_written_after_its_note_names_it() {
    for restart in [false, true] {
        let row = json!({ "event": BACK, "stage": "instead", "minutes": 10, "per_day": 10 });
        let mut fleet = Fleet::waking(json!([row]), 0).await;
        let mut up = fleet.start().await;
        fleet.bus.cut(ITEM, 0);
        fleet.rolled_back("e1", "bridge").await;
        stuck(&mut up, "e1").await;
        let notes = fleet.noted(1).await;
        assert_eq!(notes[0].body["stage"], "instead");
        fleet.counted("20261218", 1).await;
        // The sender and the waker have both looked meanwhile.
        fleet.check("delivery").await;
        assert_eq!(fleet.item("e1").await, None);
        if restart {
            up.stop().await;
            up = fleet.start().await;
        }
        fleet.after(30);
        let item = fleet.once(ITEM, |v| v["wake"] == notes[0].env.id).await;
        assert_eq!(item["next_at"], "20261218T001000Z");
        assert_eq!(handled(&mut up, "e1").await, Handled::Done);
        let answer = message(&notes[0].env.id);
        fleet.says(&mut up, "deputy", "m-1", answer).await;
        assert!(fleet.attempts.recv().await.unwrap().said.is_some());
        assert_eq!(notes_of(&fleet.bus).len(), 1);
    }
}

/// An answered event that no channel took is due again at the very end of its wait. After a
/// restart it still has its answer and its time.
#[tokio::test]
async fn a_retry_at_the_end_of_the_wait_is_not_held_again() {
    let mut fleet = Fleet::holding().await;
    fleet.script.answers.lock().unwrap().push_back(Some("down"));
    let mut up = fleet.start().await;
    let note = fleet.held(&mut up).await;
    fleet.after(270);
    fleet.says(&mut up, "deputy", "m-1", message(&note)).await;
    let first = fleet.attempts.recv().await.unwrap();
    let item = fleet.settled("e1", "unsent", "down").await;
    assert_eq!(item["next_at"], "20261218T001000Z");
    up.stop().await;
    fleet.after(10);
    let mut up = fleet.start().await;
    assert_eq!(fleet.check("delivery").await.0, Level::Warn);
    let mut second = message(&note);
    second["text"] = json!("Something else.");
    fleet.says(&mut up, "deputy", "m-2", second).await;
    fleet.quiet().await;
    fleet.after(20);
    assert_eq!(fleet.attempts.recv().await.unwrap(), first);
    let item = fleet.settled("e1", "sent", "").await;
    assert_eq!(item["said"]["id"], "m-1");
}

/// However many tasks the event has, and however long the link would be, the longest message
/// of the deputy goes out above them.
#[tokio::test]
async fn a_long_message_of_the_deputy_fits_above_many_tasks() {
    let row = json!({ "event": stall::KIND, "stage": "instead", "minutes": 10, "per_day": 10 });
    for (link, shown) in [(30, 30), (1000, 1000), (1001, 0), (3800, 0)] {
        let mut fleet = Fleet::waking(json!([row]), 5).await;
        let mut tuned = settings();
        // The link is the address and a slash.
        tuned.console_url = Some(format!("{:c<1$}", "https://console.example/", link - 1));
        fleet.live = Arc::new(Live::fixed(tuned));
        let mut up = fleet.start().await;
        let (event, _) = with_long_tasks(60);
        fleet.inject_stall(&event);
        assert_eq!(handled(&mut up, "tasks-60").await, Handled::Done);
        fleet.after(300);
        let note = fleet.noted(1).await[0].env.id.clone();
        fleet
            .once("doc.notifier.item.tasks-60", |v| v["wake"] == note)
            .await;
        let text = "d".repeat(1500);
        let body = json!({ "type": "message", "text": text, "note": note });
        fleet.says(&mut up, "deputy", "m-1", body).await;
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(sent.said, Some(text));
        assert_eq!(sent.link.len(), shown);
        assert!(sent.title.contains("more, see hgl-ai notifier tasks "));
        assert!(sent.text().len() + sent.link.len() <= 4000);
        up.stop().await;
    }
}
