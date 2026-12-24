//! The stage `instead`: an event waits for the deputy, on the played clock, and nothing
//! that the deputy does or leaves undone keeps it from the owner.

use super::{
    wakes::{BACK, notes_of},
    *,
};
use hgl_ai_notifier::{schema, wake};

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

    /// Nothing has gone to a channel, also once the sender has looked again.
    async fn quiet(&mut self) {
        self.check("delivery").await;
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
    fleet.rule("urgent", json!([{ "event": kind }])).await;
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

/// The events are gathered for less than the rules say, so that the deputy has time.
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
    fleet.after(60);
    assert_eq!(fleet.attempts.recv().await.unwrap().said, None);
}
