//! What wakes the deputy: each stage of the rules' `wakes`, on the played clock.

use super::*;
use hgl_ai_kit::{Message, hub::nats::MAX_MESSAGE_BYTES};
use hgl_ai_notifier::{schema, wake};

pub(super) const BACK: &str = "evt.deploy.rolled_back";

pub(super) fn notes_of(bus: &MemoryHub) -> Vec<Message> {
    let stored = bus.stored().into_iter();
    let notes = stored.filter(|s| s.subject.starts_with("note."));
    notes.map(|s| s.decode().unwrap()).collect()
}

impl Fleet {
    /// The rules get a deputy and these `wakes`.
    pub(super) async fn waking(rows: Value, gather: u64) -> Self {
        let fleet = Fleet::new(&[]).await;
        fleet.bus.grant("notifier", "note.>");
        fleet
            .rule("wakes", json!({ "rows": rows, "gather_minutes": gather }))
            .await;
        let deputy = json!({ "host": "host-a", "models": {}, "default": "quick" });
        fleet.rule("deputy", deputy).await;
        fleet
    }

    pub(super) async fn rule(&self, section: &str, value: Value) {
        let rules = self.bus.connect("rules");
        let mut now = rules.doc_get(RULES).await.unwrap().unwrap();
        now.value[section] = value;
        let written = rules.doc_update(RULES, now.value, now.revision).await;
        written.unwrap();
    }

    pub(super) async fn rolled_back(&self, id: &str, unit: &str) {
        self.rolled_back_on("host-a", id, unit).await;
    }

    async fn rolled_back_on(&self, host: &str, id: &str, unit: &str) {
        let commit = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let build = "20261218-021501-7f3a01";
        let body = json!({ "host": host, "unit": unit, "version": commit, "prior": commit,
            "build": build, "prior_build": build, "reason": "health" });
        self.publish("deploy", BACK, id, About::default(), body)
            .await;
    }

    /// The notes, once there are `n`.
    pub(super) async fn noted(&self, n: usize) -> Vec<Message> {
        self.bus.until(|bus| notes_of(bus).len() >= n).await;
        notes_of(&self.bus)
    }

    /// The document `name`, once `ready` holds of it.
    pub(super) async fn once(&self, name: &str, ready: impl Fn(&Value) -> bool) -> Value {
        use futures::StreamExt;
        let mut writes = self.notifier().doc_watch(name).await.unwrap();
        loop {
            let value = writes.next().await.unwrap().unwrap().value;
            if ready(&value) {
                return value;
            }
        }
    }

    /// The wakes, events and notes of the only row on `day`, once `notes` are recorded.
    pub(super) async fn counted(&self, day: &str, notes: u64) -> [u64; 3] {
        let ready = |v: &Value| v["days"][day][0]["notes"] == notes;
        let record = self.once(wake::RECORD, ready).await;
        ["wakes", "events", "notes"].map(|n| record["days"][day][0][n].as_u64().unwrap())
    }
}

#[tokio::test]
async fn the_stage_count_starts_nothing() {
    let rows = json!([{ "event": BACK, "stage": "count" }]);
    let mut fleet = Fleet::waking(rows, 5).await;
    let mut up = fleet.start().await;
    for (id, unit) in [
        ("e1", "bridge"),
        ("e2", "bridge"),
        ("e3", "lander"),
        ("e4", "bridge"),
    ] {
        fleet.rolled_back(id, unit).await;
        // The owner has each at once.
        fleet.attempts.recv().await.unwrap();
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        fleet.after(60);
    }
    assert_eq!(fleet.counted("20261218", 0).await, [2, 4, 0]);
    let open_query = wake::parse(&["--open"]).unwrap();
    let during = wake::show(&fleet.notifier(), &open_query).await.unwrap();
    let open = during.value["open"].as_array().unwrap();
    assert_eq!(open.len(), 2);
    assert_eq!(open[0]["subject"], "unit bridge");
    assert_eq!(open[0]["events"], 3);
    assert_eq!(open[1]["subject"], "unit lander");
    assert_eq!(open[1]["events"], 1);
    // The time is over five minutes after the first, however many came.
    fleet.after(60);
    fleet.rolled_back("e5", "bridge").await;
    assert_eq!(handled(&mut up, "e5").await, Handled::Done);
    assert_eq!(fleet.counted("20261218", 0).await, [3, 5, 0]);
    let line = "evt.deploy.rolled_back (count): 3 today, 3 in 7 days";
    assert_eq!(fleet.check("wakes").await, (Level::Ok, line.into()));
    let query = wake::Query::default();
    let done = wake::show(&fleet.notifier(), &query).await.unwrap();
    assert_eq!(
        done.text,
        "20261218\n  evt.deploy.rolled_back (count): 3 wakes of 5 events, 0 notes sent\n"
    );
    assert_eq!(done.value["days"][0]["rows"][0]["wakes"], 3);
    assert!(notes_of(&fleet.bus).is_empty());
    assert_eq!(fleet.item("e1").await.unwrap().get("wake"), None);
}

/// The settings cap the time of the rules and name the long rows, and each write of the record
/// says which cap it had.
#[tokio::test]
async fn the_settings_cap_the_minutes_and_the_rows() {
    let long = json!({ "event": BACK, "when": { "unit": ["bridge", "u".repeat(600)] },
        "stage": "beside", "per_day": 10 });
    let mut fleet = Fleet::waking(json!([long]), 60).await;
    let mut settings = settings();
    settings.tuning.wake_most_minutes = 2;
    settings.tuning.wake_row_bytes = 512;
    fleet.live = Arc::new(Live::fixed(settings));
    let mut up = fleet.start().await;
    fleet.rolled_back("e1", "bridge").await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "e1").await, Handled::Done);
    let record = fleet.once(wake::RECORD, |_| true).await;
    assert_eq!(record["most_minutes"], 2);
    let named = &record["days"]["20261218"][0]["when"]["(row)"][0];
    assert!(named.as_str().unwrap().starts_with("sha256:"), "{named}");
    fleet.after(119);
    fleet.check("wakes").await;
    assert!(notes_of(&fleet.bus).is_empty());
    fleet.after(1);
    fleet.noted(1).await;
    assert_eq!(fleet.counted("20261218", 1).await, [1, 1, 1]);
    let record = fleet.once(wake::RECORD, |_| true).await;
    assert_eq!(record["most_minutes"], 2);
}

/// A setting that changes while a note is on its way is in the record once the note is.
#[tokio::test]
async fn the_record_of_a_sent_note_has_the_setting_of_that_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.toml");
    let write = |most: u32| {
        let text = format!(
            "[notifier]\n[[notifier.notify]]\nkind = \"ntfy\"\nurl = \"https://ntfy.example/a\"\n\
             [notifier.tuning]\nwake_most_minutes = {most}"
        );
        std::fs::write(&path, text).unwrap();
    };
    write(10);
    let rows = json!([{ "event": BACK, "stage": "beside", "per_day": 10 }]);
    let mut fleet = Fleet::waking(rows, 5).await;
    fleet.live = Arc::new(Live::at(path.clone()));
    let mut up = fleet.start().await;
    fleet.rolled_back("e1", "bridge").await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "e1").await, Handled::Done);
    // After the note is fixed, and before it is out.
    let gate = fleet.bus.gate(&format!("wrote:{}", wake::RECORD));
    fleet.after(300);
    gate.reached().await;
    let sending = fleet.once(wake::RECORD, |v| v["open"][0]["post"] == "sending");
    assert_eq!(sending.await["most_minutes"], 10);
    write(7);
    gate.open();
    let sent = |v: &Value| v["days"]["20261218"][0]["notes"] == 1;
    assert_eq!(fleet.once(wake::RECORD, sent).await["most_minutes"], 7);
}

/// More gathers than one document of the hub can hold: the next event is still counted.
#[tokio::test]
async fn an_oversized_record_counts_on() {
    let rows = json!([{ "event": BACK, "stage": "count" }]);
    let fleet = Fleet::waking(rows, 1440).await;
    let gathering = |n: u64| {
        json!({ "row": { "event": BACK }, "stage": "count", "subject": format!("unit u-{n}"),
            "first": { "kind": BACK, "id": format!("e-{n}"), "title": "t".repeat(1000),
                "link": "l" },
            "more": 0, "at": "20261218T000000Z", "until": "20261219T000000Z",
            "note": format!("n-{n}"), "post": "none" })
    };
    let open: Vec<_> = (0..1200).map(gathering).collect();
    let counted = json!([{ "event": BACK, "stage": "count", "wakes": 1200, "events": 1200,
        "notes": 0 }]);
    let record = json!({ "days": { "20261218": counted }, "open": open, "seen": [] });
    assert!(record.to_string().len() > MAX_MESSAGE_BYTES);
    let hub = fleet.notifier();
    hub.doc_create(wake::RECORD, record).await.unwrap();
    let mut up = fleet.start().await;
    // One joins a wake that is there, and one is a new wake.
    fleet.rolled_back("e1", "u-7").await;
    fleet.rolled_back("e2", "bridge").await;
    assert_eq!(handled(&mut up, "e2").await, Handled::Done);
    assert_eq!(fleet.counted("20261218", 0).await, [1201, 1202, 0]);
    let record = hub.doc_get(wake::RECORD).await.unwrap().unwrap().value;
    assert!(record.to_string().len() <= MAX_MESSAGE_BYTES);
}

/// Three rows of one day, each of which nearly fills a document of the rules.
#[tokio::test]
async fn long_rows_of_one_day_are_all_counted() {
    let mut fleet = Fleet::waking(json!([]), 5).await;
    let mut up = fleet.start().await;
    for id in ["e1", "e2", "e3"] {
        let mut units: Vec<_> = (0..40_000).map(|n| format!("{id}-{n:05}")).collect();
        units.push("bridge".into());
        let row = json!({ "event": BACK, "when": { "unit": units }, "stage": "count" });
        assert!(row.to_string().len() > 400_000);
        fleet.rule("wakes", json!({ "rows": [row] })).await;
        fleet.rolled_back(id, "bridge").await;
        fleet.attempts.recv().await.unwrap();
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        // Health finds the count of the row in force, and does not list its units.
        let (level, detail) = fleet.check("wakes").await;
        assert_eq!(level, Level::Ok);
        assert!(detail.ends_with(" (count): 1 today, 1 in 7 days"));
        assert!(detail.len() < 1000);
    }
    let hub = fleet.notifier();
    let record = hub.doc_get(wake::RECORD).await.unwrap().unwrap().value;
    assert!(record.to_string().len() <= MAX_MESSAGE_BYTES);
    let rows = record["days"]["20261218"].as_array().unwrap();
    let counts: Vec<_> = rows.iter().map(|r| (&r["wakes"], &r["events"])).collect();
    assert_eq!(counts, [(&json!(1), &json!(1)); 3]);
}

/// The counts of a day that was too full are shown, and the notes as the limit has them.
#[tokio::test]
async fn health_shows_rows_that_are_counted_together() {
    let rows = json!([
        { "event": BACK, "stage": "beside", "per_day": 5 },
        { "event": BACK, "when": { "unit": ["lander"] }, "stage": "beside", "per_day": 9 },
        { "event": BACK, "stage": "count" },
    ]);
    let fleet = Fleet::waking(rows, 0).await;
    let all = |wakes: u64, notes: u64| {
        json!({ "event": BACK, "when": { "(rows)": ["others"] }, "stage": "beside",
            "wakes": wakes, "events": wakes, "notes": notes })
    };
    let record = json!({ "days": { "20261217": [all(10, 2)], "20261218": [all(100, 5)] } });
    let hub = fleet.notifier();
    hub.doc_create(wake::RECORD, record).await.unwrap();
    let mut up = fleet.start().await;
    fleet.rolled_back("e1", "bridge").await;
    assert_eq!(handled(&mut up, "e1").await, Handled::Done);
    let detail = "evt.deploy.rolled_back (rows)=others (beside) has the counts of several \
                  rows, as the record was full; \
                  evt.deploy.rolled_back (beside): at least 1 today, at least 1 in 7 days, \
                  5 of at most 5 notes today; \
                  evt.deploy.rolled_back (rows)=others (beside): 100 today, 110 in 7 days, \
                  5 notes today; \
                  evt.deploy.rolled_back unit=lander (beside): at least 0 today, \
                  at least 0 in 7 days, 5 of at most 9 notes today; \
                  evt.deploy.rolled_back (count): 1 today, 1 in 7 days";
    assert_eq!(fleet.check("wakes").await, (Level::Warn, detail.into()));
    assert!(notes_of(&fleet.bus).is_empty());
    // The next day has its counts by row, and the week still has the others.
    fleet.after(86_400);
    let (_, detail) = fleet.check("wakes").await;
    let line = "(beside): 0 today, at least 1 in 7 days, 0 of at most 5 notes today; ";
    assert!(detail.contains(line), "{detail}");
    let line = "(rows)=others (beside): 0 today, 110 in 7 days, 0 notes today; ";
    assert!(detail.contains(line), "{detail}");
}

/// An earlier version kept a long subject whole: what comes after the upgrade joins it.
#[tokio::test]
async fn an_event_joins_the_gathering_of_a_long_subject_from_before() {
    let rows = json!([{ "event": "evt.builder.fault", "stage": "beside", "per_day": 10 }]);
    let fleet = Fleet::waking(rows, 5).await;
    let step = format!("checks-{}", "a".repeat(1100));
    let inject = |id: &str| {
        let mut event: Value = serde_json::from_slice(&fault("installed")).unwrap();
        event["env"]["id"] = json!(id);
        event["body"]["step"] = json!(step);
        let bytes = serde_json::to_vec(&event).unwrap();
        fleet.bus.inject("evt.builder.fault", bytes);
    };
    let mut up = fleet.start().await;
    inject("f1");
    assert_eq!(handled(&mut up, "f1").await, Handled::Done);
    up.stop().await;
    let hub = fleet.notifier();
    let mut doc = hub.doc_get(wake::RECORD).await.unwrap().unwrap();
    let subject = &mut doc.value["open"][0]["subject"];
    assert!(subject.as_str().unwrap().starts_with("sha256:"));
    *subject = json!(format!("demo {step}"));
    let written = hub.doc_update(wake::RECORD, doc.value, doc.revision).await;
    written.unwrap();
    let mut up = fleet.start().await;
    inject("f2");
    assert_eq!(handled(&mut up, "f2").await, Handled::Done);
    assert_eq!(fleet.counted("20261218", 0).await, [1, 2, 0]);
    fleet.after(300);
    assert_eq!(fleet.counted("20261218", 1).await, [1, 2, 1]);
    let notes = notes_of(&fleet.bus);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["more"], 1);
}

#[tokio::test]
async fn the_stage_beside_sends_one_note_for_a_subject() {
    let rows = json!([{ "event": BACK, "stage": "beside", "per_day": 10 }]);
    let mut fleet = Fleet::waking(rows, 5).await;
    let mut up = fleet.start().await;
    for (id, unit) in [
        ("e1", "bridge"),
        ("e2", "bridge"),
        ("e3", "lander"),
        ("e4", "bridge"),
    ] {
        fleet.rolled_back(id, unit).await;
        // The owner waits for nothing.
        fleet.attempts.recv().await.unwrap();
        assert_eq!(handled(&mut up, id).await, Handled::Done);
    }
    fleet.after(299);
    fleet.check("wakes").await;
    assert!(notes_of(&fleet.bus).is_empty());
    fleet.after(1);
    let notes = fleet.noted(2).await;
    assert_eq!(fleet.counted("20261218", 2).await, [2, 4, 2]);
    let title = "bridge a1b2c3d4e5f6 rolled back on host-a: health";
    assert_eq!(
        notes[0].body,
        json!({ "stage": "beside", "more": 2, "event": { "kind": BACK, "id": "e1",
            "title": title, "link": "https://console.example/" } })
    );
    assert_eq!(notes[1].body["event"]["id"], "e3");
    assert_eq!(notes[1].body.get("more"), None);
    for note in &notes {
        assert_eq!(note.env.kind, "note.wake");
        assert_eq!(note.env.to.as_deref(), Some("deputy"));
        assert!(schema::accepts("note.wake.v1", &note.body));
    }
    // Each item names the note that was sent for it, and is sent as ever.
    for (id, note) in [("e1", 0), ("e2", 0), ("e4", 0), ("e3", 1)] {
        let name = format!("doc.notifier.item.{id}");
        let ready = |v: &Value| v["wake"] == notes[note].env.id && v["state"] == "sent";
        let item = fleet.once(&name, ready).await;
        assert!(schema::accepts("doc.notifier.item.v1", &item));
    }
    assert!(fleet.attempts.try_recv().is_err(), "sent once");
}

/// An event that no row makes urgent can wake the deputy, and the owner gets no more of it.
#[tokio::test]
async fn the_two_lists_of_rows_are_apart() {
    let rows = json!([{ "event": "evt.coordinator.decision", "when": { "action": ["alert"] },
        "stage": "beside", "per_day": 10 }]);
    let mut fleet = Fleet::waking(rows, 0).await;
    let mut up = fleet.start().await;
    fleet.decision("route-1", "escalate", "why").await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "route-1").await, Handled::Done);
    fleet.decision("route-2", "alert", "a long queue").await;
    let notes = fleet.noted(1).await;
    assert_eq!(notes[0].body["event"]["id"], "route-2");
    assert_eq!(fleet.counted("20261218", 1).await, [1, 1, 1]);
    assert_eq!(fleet.item("route-2").await, None);
    assert!(fleet.attempts.try_recv().is_err());
}

/// A release needs no row to reach the owner. One of `wakes` counts it as any event.
#[tokio::test]
async fn a_release_wakes_the_deputy_by_its_row() {
    let rows = json!([{ "event": "evt.release.published", "stage": "beside", "per_day": 1 }]);
    let mut fleet = Fleet::waking(rows, 0).await;
    let _up = fleet.start().await;
    fleet.published(&release("without-a-question"));
    let sent = fleet.attempts.recv().await.unwrap();
    let notes = fleet.noted(1).await;
    let event = &notes[0].body["event"];
    assert_eq!(event["title"], "hgraph 0.9.42 is out");
    assert_eq!(event["link"], sent.link);
    let name = "doc.notifier.item.01JFX450100000000000000001";
    let named = |v: &Value| v["wake"] == notes[0].env.id && v["state"] == "sent";
    fleet.once(name, named).await;
    assert_eq!(fleet.counted("20261218", 1).await, [1, 1, 1]);
    assert!(fleet.attempts.try_recv().is_err(), "told once");
}

/// Rules that cannot be read hold back no release.
#[tokio::test]
async fn a_release_is_told_whatever_the_rules_are() {
    let mut fleet = Fleet::waking(json!([]), 0).await;
    fleet.rule("urgent", json!(["evt.x.y"])).await;
    let mut up = fleet.start().await;
    fleet.published(&release("without-a-question"));
    fleet.attempts.recv().await.unwrap();
    let id = "01JFX450100000000000000001";
    assert_eq!(handled(&mut up, id).await, Handled::Done);
}

/// Nor the line of a standing role.
#[tokio::test]
async fn a_move_is_told_whatever_the_rules_are() {
    let mut fleet = Fleet::waking(json!([]), 0).await;
    fleet.rule("urgent", json!(["evt.x.y"])).await;
    let mut up = fleet.start().await;
    fleet.placed(&place("controller-moved"));
    fleet.attempts.recv().await.unwrap();
    let id = "place-moved-controller-2";
    assert_eq!(handled(&mut up, id).await, Handled::Done);
}

#[tokio::test]
async fn past_the_limit_of_a_day_no_note_is_sent_and_the_count_goes_on() {
    let rows = json!([{ "event": BACK, "stage": "beside", "per_day": 2 }]);
    let mut fleet = Fleet::waking(rows, 0).await;
    let mut up = fleet.start().await;
    fleet.after(86_399);
    for (id, unit) in [("e1", "a"), ("e2", "b"), ("e3", "c")] {
        fleet.rolled_back(id, unit).await;
        fleet.attempts.recv().await.unwrap();
        assert_eq!(handled(&mut up, id).await, Handled::Done);
    }
    assert_eq!(fleet.counted("20261218", 2).await, [3, 3, 2]);
    let line = "evt.deploy.rolled_back (beside): 3 today, 3 in 7 days, 2 of at most 2 notes today";
    assert_eq!(fleet.check("wakes").await, (Level::Ok, line.into()));
    // Midnight, UTC.
    fleet.after(1);
    fleet.rolled_back("e4", "d").await;
    let notes = fleet.noted(3).await;
    let woke: Vec<_> = notes.iter().map(|n| &n.body["event"]["id"]).collect();
    assert_eq!(woke, ["e1", "e2", "e4"]);
    assert_eq!(fleet.counted("20261219", 1).await, [1, 1, 1]);
    assert_eq!(fleet.counted("20261218", 2).await, [3, 3, 2]);
}

/// Stopped before the event is acknowledged, before its note is due, and after the note is
/// sent and before that is recorded.
#[tokio::test]
async fn a_restart_between_the_event_and_the_note_sends_one_note() {
    let rows = json!([{ "event": BACK, "stage": "beside", "per_day": 10 }]);
    let fleet = Fleet::waking(rows, 5).await;
    let up = fleet.start().await;
    fleet.bus.cut("ack:EVT/2", 0);
    fleet.rolled_back("e1", "bridge").await;
    up.running.join().await.unwrap_err();
    up.sender.abort();
    let mut up = fleet.start().await;
    assert_eq!(handled(&mut up, "e1").await, Handled::Done);
    assert_eq!(fleet.counted("20261218", 0).await, [1, 1, 0]);
    up.stop().await;
    assert!(notes_of(&fleet.bus).is_empty());
    fleet.after(600);
    // The first write fixes what the note says, the second records that it is sent.
    let point = format!("put:{}", wake::RECORD);
    let (fixing, recording) = (fleet.bus.gate(&point), fleet.bus.gate(&point));
    let up = fleet.start().await;
    fixing.reached().await;
    assert!(notes_of(&fleet.bus).is_empty());
    fixing.open();
    recording.reached().await;
    assert_eq!(notes_of(&fleet.bus).len(), 1);
    up.stop().await;
    let _up = fleet.start().await;
    assert_eq!(fleet.counted("20261218", 1).await, [1, 1, 1]);
    let notes = notes_of(&fleet.bus);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body.get("more"), None);
}

/// The unit was down past the end of a gathering: its note goes at the start, before the
/// event that came meanwhile is read. That one is of the same wake, and names its note.
#[tokio::test]
async fn an_event_read_after_its_note_went_joins_that_wake() {
    let rows = json!([{ "event": BACK, "stage": "beside", "per_day": 10 }]);
    let fleet = Fleet::waking(rows, 5).await;
    let mut up = fleet.start().await;
    fleet.rolled_back("e1", "bridge").await;
    assert_eq!(handled(&mut up, "e1").await, Handled::Done);
    up.stop().await;
    fleet.after(60);
    fleet.rolled_back("e2", "bridge").await;
    fleet.after(600);
    let reading = fleet.bus.gate("create:doc.notifier.item.e2");
    let mut up = fleet.start().await;
    reading.reached().await;
    let notes = fleet.noted(1).await;
    assert_eq!(notes[0].body.get("more"), None);
    assert_eq!(fleet.counted("20261218", 1).await, [1, 1, 1]);
    reading.open();
    assert_eq!(handled(&mut up, "e2").await, Handled::Done);
    for id in ["e1", "e2"] {
        let name = format!("doc.notifier.item.{id}");
        let named = |v: &Value| v["wake"] == notes[0].env.id;
        fleet.once(&name, named).await;
    }
    assert_eq!(fleet.counted("20261218", 1).await, [1, 2, 1]);
    assert_eq!(notes_of(&fleet.bus).len(), 1);
}

/// Each row counts the event. One note tells of it, by the first row with room for one.
#[tokio::test]
async fn an_event_of_two_rows_counts_for_both_and_sends_one_note() {
    let rows = json!([
        { "event": BACK, "stage": "beside", "per_day": 1 },
        { "event": BACK, "when": { "unit": ["bridge"] }, "stage": "beside", "per_day": 10 },
    ]);
    let fleet = Fleet::waking(rows, 0).await;
    let mut up = fleet.start().await;
    for (id, second) in [("e1", 0), ("e2", 1)] {
        fleet.rolled_back(id, "bridge").await;
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        let sent = |v: &Value| {
            let rows = &v["days"]["20261218"];
            rows[0]["notes"] == 1 && rows[1]["notes"] == second
        };
        fleet.once(wake::RECORD, sent).await;
    }
    let record = fleet.once(wake::RECORD, |_| true).await;
    for row in [0, 1] {
        let row = &record["days"]["20261218"][row];
        assert_eq!((&row["wakes"], &row["events"]), (&json!(2), &json!(2)));
    }
    let notes = notes_of(&fleet.bus);
    let woke: Vec<_> = notes.iter().map(|n| &n.body["event"]["id"]).collect();
    assert_eq!(woke, ["e1", "e2"]);
}

/// The second event joins what the later row only counted, as the first row's note told of
/// it. No note tells of the second, so the later row sends one.
#[tokio::test]
async fn an_event_that_only_the_later_row_matches_has_its_note() {
    let rows = json!([
        { "event": BACK, "when": { "host": ["host-a"] }, "stage": "beside", "per_day": 10 },
        { "event": BACK, "stage": "beside", "per_day": 10 },
    ]);
    let fleet = Fleet::waking(rows, 5).await;
    let mut up = fleet.start().await;
    // The third is of both rows, and the first row's note tells of it.
    for (id, host) in [("e1", "host-a"), ("e2", "host-b"), ("e3", "host-a")] {
        fleet.rolled_back_on(host, id, "bridge").await;
        assert_eq!(handled(&mut up, id).await, Handled::Done);
    }
    fleet.after(300);
    let notes = fleet.noted(2).await;
    let told: Vec<_> = notes
        .iter()
        .map(|n| (&n.body["event"]["id"], n.body.get("more")))
        .collect();
    assert_eq!(
        told,
        [(&json!("e1"), Some(&json!(1))), (&json!("e2"), None)]
    );
    for (id, note) in [("e1", 0), ("e3", 0), ("e2", 1)] {
        let name = format!("doc.notifier.item.{id}");
        let named = |v: &Value| v["wake"] == notes[note].env.id;
        fleet.once(&name, named).await;
    }
    let sent = |v: &Value| {
        let rows = &v["days"]["20261218"];
        rows[0]["notes"] == 1 && rows[1]["notes"] == 1
    };
    let record = fleet.once(wake::RECORD, sent).await;
    let rows = &record["days"]["20261218"];
    let counts = [&rows[0], &rows[1]].map(|r| (r["wakes"].as_u64(), r["events"].as_u64()));
    assert_eq!(counts, [(Some(1), Some(2)), (Some(1), Some(3))]);
}

/// The deputy's answer to a wake is an event too.
#[tokio::test]
async fn what_the_deputy_sends_does_not_wake_it() {
    let rows = json!([{ "event": "evt.roles.question", "stage": "beside", "per_day": 10 }]);
    let fleet = Fleet::waking(rows, 0).await;
    let mut up = fleet.start().await;
    for (id, seat) in [("m-1", "deputy"), ("m-2", "seat-ctl")] {
        let about = About {
            ask: Some("q-00000001".into()),
            ..About::default()
        };
        let draft = Draft::new("evt.roles.question", ask("p3", "Which?"));
        let draft = draft.id(id).about(about).from_seat(seat, seat);
        let bridge = fleet.bus.connect("bridge.host-a");
        bridge.publish(draft).await.unwrap();
        assert_eq!(handled(&mut up, id).await, Handled::Done);
    }
    let notes = fleet.noted(1).await;
    assert_eq!(notes[0].body["event"]["id"], "m-2");
    assert_eq!(fleet.counted("20261218", 1).await, [1, 1, 1]);
}

/// What cannot wake the deputy is counted, health says why, and nothing is held back.
#[tokio::test]
async fn without_a_deputy_or_with_a_bad_row_the_owner_has_the_event_as_ever() {
    for (row, why) in [
        (
            json!({ "event": BACK, "stage": "beside", "per_day": 10 }),
            "the rules have no deputy, so no note is sent",
        ),
        (
            json!({ "event": BACK, "stage": "instead", "minutes": 10, "per_day": 10 }),
            "the rules have no deputy, so no note is sent",
        ),
        (json!({ "event": BACK }), "the rules' wakes: "),
    ] {
        let mut fleet = Fleet::waking(json!([row]), 0).await;
        if row.get("stage").is_some() {
            let rules = fleet.bus.connect("rules");
            let mut now = rules.doc_get(RULES).await.unwrap().unwrap();
            now.value.as_object_mut().unwrap().remove("deputy");
            let written = rules.doc_update(RULES, now.value, now.revision).await;
            written.unwrap();
        }
        let mut up = fleet.start().await;
        fleet.rolled_back("e1", "bridge").await;
        fleet.attempts.recv().await.unwrap();
        assert_eq!(handled(&mut up, "e1").await, Handled::Done);
        if row.get("stage").is_some() {
            assert_eq!(fleet.counted("20261218", 0).await, [1, 1, 0]);
        }
        let (level, detail) = fleet.check("wakes").await;
        assert_eq!(level, Level::Warn);
        assert!(detail.starts_with(why), "{detail}");
        assert!(notes_of(&fleet.bus).is_empty());
    }
}

#[tokio::test]
async fn wakes_show_reads_open_and_filtered_groups_from_hub() {
    let rows = json!([
        { "event": BACK, "stage": "beside", "per_day": 10 },
        { "event": "evt.coordinator.decision", "stage": "count" },
    ]);
    let mut fleet = Fleet::waking(rows, 5).await;
    let mut up = fleet.start().await;
    fleet.rolled_back("e1", "bridge").await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "e1").await, Handled::Done);
    fleet.rolled_back("e2", "bridge").await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "e2").await, Handled::Done);
    fleet.decision("d1", "alert", "queue").await;
    assert_eq!(handled(&mut up, "d1").await, Handled::Done);

    let raw = "--open --event evt.deploy. --stage beside";
    let args: Vec<&str> = raw.split_whitespace().collect();
    let query = wake::parse(&args).unwrap();
    let done = wake::show(&fleet.notifier(), &query).await.unwrap();
    assert_eq!(done.value["days"][0]["day"], "20261218");
    let rows = done.value["days"][0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let open = done.value["open"].as_array().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0]["subject"], "unit bridge");
    assert_eq!(open[0]["events"], 2);
    assert_eq!(open[0]["post"], "waits");
    let text = &done.text;
    assert!(text.contains("open\n  unit bridge: "), "{text}");
}
