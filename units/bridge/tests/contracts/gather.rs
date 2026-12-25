//! The workers' lines for the context layers wait for the tick of the schedule `distil`, and
//! one turn takes them (hgl-ai#5111). The desk plays the seat that they are for.
use super::*;
use futures::StreamExt;

/// The rules with the schedule. What fires it is the test's own.
fn gathering() -> Value {
    let mut rules = worker_rules();
    rules["schedules"] = json!({"distil":{"name":"distil","by":"owner","at":"20261217T000000Z",
        "spec":{"schedule":{"every":{"period":86400,"offset":0}},"not_after":3600,"grace":3600}}});
    rules
}

fn dies() -> Value {
    failed(json!({}))
}

fn note_doc(id: &str) -> String {
    format!("doc.bridge.note.{id}")
}

fn body() -> Value {
    json!({"layer":"role","role":"reviewer",
        "lines":[{"line":"Read the changed tests first.","rests_on":"REV-3"}]})
}

/// The ids of the notes that a run was started with.
fn taken(run: &Value) -> Vec<String> {
    let rows = run["notes"].as_array().unwrap().iter();
    rows.map(|row| row["note"]["env"]["id"].as_str().unwrap().to_owned())
        .collect()
}

impl W {
    async fn gathers(rules: Value) -> Self {
        let w = Self::new().await;
        w.h.change(rules).await;
        w.roles.answers(quiet());
        w
    }

    /// What a cleared worker's bridge sends.
    async fn lines(&self, id: &str) -> Place {
        self.sends_lines("desk", id, body()).await
    }

    /// The same from a worker of `repo`.
    async fn lines_of(&self, id: &str, repo: &str) -> Place {
        let about = kit::About {
            repo: Some(repo.into()),
            ..Default::default()
        };
        let hub = self.h.p.connect("bridge.second");
        let note = Draft::new("note.distil", body()).id(id).about(about);
        hub.send_note("desk", note).await.unwrap().place
    }

    async fn sends_lines(&self, to: &str, id: &str, body: Value) -> Place {
        let hub = self.h.p.connect("bridge.second");
        let note = Draft::new("note.distil", body).id(id);
        hub.send_note(to, note).await.unwrap().place
    }

    /// The bridge has these notes, and its inbox has been quiet since.
    async fn wait_with(&self, ids: &[&str]) {
        self.has(ids).await;
        self.beats(2).await;
    }

    async fn has(&self, ids: &[&str]) {
        self.h
            .p
            .hub
            .until(|hub| {
                let notes = messages(hub, "evt.bridge.note");
                let has = |id: &&str| notes.iter().any(|m| m.body["note"] == **id);
                ids.iter().all(has)
            })
            .await;
    }

    async fn tick(&self, id: &str) -> Place {
        let at = kit::clock::utc_stamp(self.h.p.clock.now());
        let body = json!({"schedule":"distil","seq":1,"due":at,"not_after":at});
        self.fires(id, body).await
    }

    /// A tick that the bridge has taken, and the beat after which its turn has every note.
    async fn ticks(&self, id: &str) {
        let tick = self.tick(id).await;
        self.h.ack(&tick).await;
        self.passes(id).await;
        self.beats(1).await;
    }

    /// Another seat gets a note after the tick `id`, which shows that no more are to come from
    /// before it.
    async fn passes(&self, id: &str) {
        self.later(1);
        let note = Draft::new("note.assign", json!({"text":"other"})).id(format!("after-{id}"));
        let hub = self.h.p.connect("coordinator");
        hub.send_note("elsewhere", note).await.unwrap();
    }

    async fn fires(&self, id: &str, body: Value) -> Place {
        let hub = self.h.p.connect("scheduler");
        let tick = Draft::new("evt.scheduler.tick", body).id(id);
        hub.publish(tick).await.unwrap().place
    }

    fn later(&self, millis: i64) {
        self.h
            .p
            .clock
            .advance(chrono::Duration::milliseconds(millis));
    }

    fn is_over(&self, place: &Place) -> bool {
        self.h.p.hub.events(place).contains(&Ev::Ack)
    }

    /// The row that health has for the notes that are kept back.
    async fn kept_back(&self) -> String {
        let hub = self.h.p.connect("operator");
        let until = self.h.p.clock.now() + chrono::Duration::hours(1);
        let draft = Draft::new("req.bridge.health", json!({}));
        let Answer::Reply(m) = hub.request(draft, until).await.unwrap() else {
            panic!("no answer")
        };
        let checks = m.body["value"]["checks"].as_array().unwrap().clone();
        let row = checks.iter().find(|c| c["name"] == "notes").unwrap();
        row.to_string()
    }
}

/// Two notes in the second of the tick, one before it and one after, also after a restart.
#[tokio::test(start_paused = true)]
async fn a_tick_takes_the_notes_from_before_it_by_the_whole_instant() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let first = w.lines("first").await;
    w.wait_with(&["first"]).await;
    // Another schedule's tick lets nothing go, and one that breaks its contract neither.
    let mut other = json!({"schedule":"watch","seq":1,"due":"20261217T000000Z",
        "not_after":"20261217T000000Z"});
    let watch = w.fires("tick-watch", other.clone()).await;
    w.h.ack(&watch).await;
    other["schedule"] = json!("distil");
    other["seq"] = json!(0);
    let broken = w.fires("tick-broken", other).await;
    w.h.p
        .hub
        .until(|hub| hub.events(&broken).contains(&Ev::Term))
        .await;
    assert!(w.roles.runs().is_empty());

    w.later(100);
    let before = w.lines("before").await;
    w.has(&["before"]).await;
    w.later(800);
    let tick = w.tick("tick-1").await;
    w.later(50);
    let after = w.lines("after").await;
    w.has(&["after"]).await;
    w.h.ack(&tick).await;
    w.beats(1).await;
    for place in [&first, &before] {
        w.h.ack(place).await;
    }
    assert_eq!(taken(&w.roles.runs()[0]), ["first", "before"]);
    let gathered = w.h.doc(SEAT).await["gathered"].clone();
    assert_eq!(gathered["tick"], "tick-1");
    assert!(
        gathered["at"].as_str().unwrap().contains(".900"),
        "{gathered}"
    );

    running.stop().await.unwrap();
    let running = w.start().await;
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(!w.is_over(&after));
    w.ticks("tick-2").await;
    w.h.ack(&after).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 2);
    assert_eq!(taken(&runs[1]), ["after"]);
    running.stop().await.unwrap();
    w.check();
}

/// The tick came while no bridge ran: one turn takes what is due all the same.
#[tokio::test(start_paused = true)]
async fn a_tick_from_before_the_start_counts() {
    let mut w = W::gathers(gathering()).await;
    let one = w.lines("one").await;
    let two = w.lines("two").await;
    w.later(1);
    let tick = w.tick("tick").await;
    w.passes("tick").await;
    let running = w.start().await;
    w.has(&["one", "two"]).await;
    w.h.ack(&tick).await;
    w.beats(2).await;
    for place in [&tick, &one, &two] {
        w.h.ack(place).await;
    }
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(taken(&runs[0]), ["one", "two"]);
    running.stop().await.unwrap();
    w.check();
}

/// The document has the tick, and the hub gives it again.
#[tokio::test(start_paused = true)]
async fn a_stop_between_the_write_of_a_tick_and_its_acknowledgement_loses_nothing() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    running.stop().await.unwrap();
    let tick = w.tick("tick").await;
    let at = kit::clock::utc_stamp(w.h.p.clock.now());
    let at = kit::clock::parse_stamp(&at).unwrap().to_rfc3339();
    let gathered = json!({"tick":"tick","at":at.replace("+00:00", "Z")});
    w.amend(PLAYED_HOST, SEAT, |d| d["gathered"] = gathered.clone())
        .await;
    w.passes("tick").await;
    let running = w.start().await;
    w.beats(3).await;
    w.h.ack(&one).await;
    w.h.ack(&tick).await;
    assert_eq!(w.h.doc(SEAT).await["gathered"], gathered);
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_long_queue_goes_in_turns_of_fifty_the_oldest_first() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let ids: Vec<_> = (0..120).map(|n| format!("n-{n}")).collect();
    let mut places = Vec::new();
    for id in &ids {
        places.push(w.lines(id).await);
    }
    let all: Vec<_> = ids.iter().map(String::as_str).collect();
    w.wait_with(&all).await;
    w.later(1);
    w.ticks("tick").await;
    for place in &places {
        w.h.ack(place).await;
    }
    let runs = w.roles.runs();
    let turns: Vec<_> = runs.iter().map(taken).collect();
    let sizes: Vec<_> = turns.iter().map(Vec::len).collect();
    assert_eq!(sizes, [50, 50, 20]);
    assert_eq!(turns.concat(), ids);
    // Each note has one end, by the turn that took it, and is stated once.
    for (run, notes) in runs.iter().zip(&turns) {
        for id in notes {
            let end = &w.h.doc(&note_doc(id)).await["end"];
            assert_eq!(end["turn"], run["turn_id"], "{id}");
        }
    }
    let mut stated = w.h.events("evt.bridge.note");
    stated.retain(|m| m.body["state"] == "ended" && m.body["end"] == "turn");
    assert_eq!(stated.len(), 120);
    let ended = w.turns("ended");
    assert_eq!(ended[0].body["notes"].as_array().unwrap().len(), 50);
    running.stop().await.unwrap();
    w.check();
}

/// A note that waits for its tick is no stall, and the others pass it.
#[tokio::test(start_paused = true)]
async fn the_other_notes_of_the_seat_pass_one_that_waits_for_its_tick() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let lines = w.lines("lines").await;
    w.wait_with(&["lines"]).await;
    w.h.state("idle", None).await;
    let row = w.kept_back().await;
    assert!(row.contains("none is kept back"), "{row}");
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    let sign_off = w.h.send_task("sign-off").await;
    w.h.ack(&sign_off).await;
    assert_eq!(notes_of(&w.roles.runs()), ["plain", "sign-off"]);

    // Also under a hold, which keeps the other one back.
    let mut held = gathering();
    held["dispatch_hold"] = json!({"holds":[hold()]});
    w.h.change(held).await;
    w.h.state("held", Some(0)).await;
    w.h.send("behind").await;
    w.h.state("held", Some(1)).await;
    w.beats(2).await;
    let row = w.kept_back().await;
    assert!(
        row.contains("behind --at") && !row.contains("lines --at"),
        "{row}"
    );
    assert!(!w.is_over(&lines));
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_deliver_takes_one_note_before_its_tick() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let one = w.lines("one").await;
    let two = w.lines("two").await;
    w.wait_with(&["one", "two"]).await;
    let deliver = ways::override_of("deliver", ways::at("two", "none"));
    ways::done(&w.h, "r1", deliver).await;
    w.h.ack(&two).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(taken(&runs[0]), ["two"]);
    assert!(!w.is_over(&one));
    running.stop().await.unwrap();
    w.check();
}

/// Without the row each note has its turn at once, also the ones that waited for a tick.
#[tokio::test(start_paused = true)]
async fn without_the_schedule_each_note_goes_at_once() {
    let mut w = W::gathers(worker_rules()).await;
    let running = w.start().await;
    for id in ["one", "two"] {
        let place = w.lines(id).await;
        w.h.ack(&place).await;
    }
    w.h.change(gathering()).await;
    let three = w.lines("three").await;
    let four = w.lines("four").await;
    w.wait_with(&["three", "four"]).await;
    assert_eq!(w.roles.runs().len(), 2);
    w.h.change(worker_rules()).await;
    w.h.ack(&three).await;
    w.h.ack(&four).await;
    let runs = w.roles.runs();
    let turns: Vec<_> = runs.iter().map(taken).collect();
    assert_eq!(turns, [["one"], ["two"], ["three"], ["four"]]);
    running.stop().await.unwrap();
    w.check();
}

/// It had asked the forge for nothing, so the same notes have one more turn, and no third.
#[tokio::test(start_paused = true)]
async fn a_turn_that_dies_before_it_wrote_runs_once_more_with_its_notes() {
    for second in [quiet(), dies()] {
        let mut w = W::gathers(gathering()).await;
        w.roles.answer(1, dies());
        w.roles.answers(second.clone());
        let running = w.start().await;
        let one = w.lines("one").await;
        let two = w.lines("two").await;
        w.wait_with(&["one", "two"]).await;
        w.later(1);
        w.ticks("tick").await;
        w.h.ack(&one).await;
        w.h.ack(&two).await;
        let runs = w.roles.runs();
        assert_eq!(runs.len(), 2);
        for run in &runs {
            assert_eq!(taken(run), ["one", "two"]);
        }
        // Each note keeps the end that the first turn wrote.
        for id in ["one", "two"] {
            let end = &w.h.doc(&note_doc(id)).await["end"];
            assert_eq!(end["turn"], runs[0]["turn_id"]);
        }
        // And is stated to have it once.
        let mut stated = w.h.events("evt.bridge.note");
        stated.retain(|m| m.body["state"] == "ended");
        assert_eq!(stated.len(), 2);
        assert!(stated.iter().all(|m| m.body["turn"] == runs[0]["turn_id"]));
        let doc = w.h.doc(SEAT).await;
        assert!(doc.get("again").is_none());
        let last = &doc["turns"][0]["body"];
        assert_eq!(last["id"], runs[1]["turn_id"]);
        let named: Vec<_> = last["notes"].as_array().unwrap().iter().collect();
        assert_eq!(
            (&named[0]["id"], &named[1]["id"]),
            (&json!("one"), &json!("two"))
        );
        // The seat goes on.
        w.roles.answers(quiet());
        let next = w.h.send("next").await;
        w.h.ack(&next).await;
        assert_eq!(w.roles.runs().len(), 3);
        running.stop().await.unwrap();
        w.check();
    }
}

/// The write went out, whatever the forge answered.
#[tokio::test(start_paused = true)]
async fn a_turn_that_dies_after_its_first_write_does_not_run_again() {
    let mut w = W::gathers(gathering()).await;
    let file = contracts().join("forge/req.forge.write.v1.examples/ok/comment.json");
    let write: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    w.roles
        .sends(1, json!({"kind":"req.forge.write","body":write["body"]}));
    w.roles.answers(dies());
    let forge = w.h.p.connect(&w.h.p.identity("forge"));
    let mut requests = forge.requests("forge").await.unwrap();
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    w.later(1);
    w.ticks("tick").await;
    let given = requests.next().await.unwrap().unwrap();
    let asked = given.message.clone().unwrap();
    // It is in the document before it is on the hub.
    assert_eq!(w.h.doc(SEAT).await["turn"]["spoke"], json!([asked.env.id]));
    let reply = kit::Reply::refused("not now").body(&asked.env.id);
    forge.answer(&asked, reply).await.unwrap();
    given.ack().await.unwrap();
    w.h.ack(&one).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert_eq!(w.turns("failed").len(), 1);
    assert!(w.h.doc(SEAT).await.get("again").is_none());
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_a_person_ended_does_not_run_again() {
    let mut w = W::gathers(gathering()).await;
    let mut ended = dies();
    ended["failure"]["ending"] = json!({"kind":"controller-ended","reason":"enough"});
    w.roles.answers(ended);
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    w.later(1);
    w.ticks("tick").await;
    w.h.ack(&one).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(w.h.doc(SEAT).await.get("again").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// A bridge stopped between two of the ends that a turn's start writes: one note has its end,
/// one has no document yet and one has a document with no end. The next bridge gives both the
/// same end. One that was dropped meanwhile is not the turn's.
#[tokio::test(start_paused = true)]
async fn a_stop_after_some_of_the_notes_have_their_end_leaves_none_out() {
    let ids = ["one", "two", "three", "four"];
    // The one that is dropped is of another repository.
    let repo = |id: &str| if id == "three" { "other" } else { "demo" };
    // The turn as a bridge writes it.
    let first = W::gathers(gathering()).await;
    first.roles.hold(1);
    let running = first.start().await;
    for id in ids {
        first.lines_of(id, repo(id)).await;
    }
    first.wait_with(&ids).await;
    first.later(1);
    first.ticks("tick").await;
    let doc = first
        .until(SEAT, |d| {
            d["turn"]["notes"].as_array().is_some_and(|n| n.len() == 4)
        })
        .await;
    let turn = doc["turn"].clone();
    assert!(turn.get("about").is_none());
    running.stop().await.unwrap();

    let mut w = W::gathers(gathering()).await;
    let mut places = Vec::new();
    for id in ids {
        places.push(w.lines_of(id, repo(id)).await);
    }
    let writer = w.h.p.connect(&w.h.p.identity("bridge"));
    let seat = json!({"kind":"control","name":"desk"});
    let value = json!({"seat":seat,"serving":PLAYED_HOST,"asks":[],"topics":[],"turns":[],
        "turn":turn});
    writer.doc_create(SEAT, value).await.unwrap();
    let by_turn = json!({"kind":"turn","turn":turn["id"],"at":turn["started_at"]});
    for (id, end) in [
        ("one", Some(by_turn.clone())),
        ("three", Some(json!({"kind":"drop","request":"r1"}))),
        ("four", None),
    ] {
        let mut note = json!({"note":id,"seat":seat});
        if let Some(end) = end {
            note["end"] = end;
        }
        writer.doc_create(&note_doc(id), note).await.unwrap();
    }
    let running = w.start().await;
    w.beats(3).await;
    for place in &places {
        w.h.ack(place).await;
    }
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(taken(&runs[0]), ["one", "two", "four"]);
    for id in ["one", "two", "four"] {
        let end = &w.h.doc(&note_doc(id)).await["end"];
        assert_eq!(*end, by_turn, "{id}");
    }
    let cut = w.turns("failed");
    assert_eq!(cut.len(), 1);
    assert_eq!(cut[0].body["id"], turn["id"]);
    assert_eq!(cut[0].body["ending"], json!({"kind":"restart"}));
    assert_eq!(cut[0].body["notes"].as_array().unwrap().len(), 3);
    for event in w.h.events("evt.bridge.turn") {
        let about = event.env.about.as_ref();
        let repo = about.and_then(|about| about.repo.as_deref());
        assert_eq!(repo, Some("demo"), "{}", event.body["phase"]);
    }
    running.stop().await.unwrap();
    w.check();
}

/// Two notes are on the hub before the tick, and the bridge may hear of that first.
#[tokio::test(start_paused = true)]
async fn a_tick_waits_for_the_notes_that_are_on_their_way() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let one = w.lines("one").await;
    // The inbox has been quiet, and an earlier tick was met.
    w.wait_with(&["one"]).await;
    let two = w.lines("two").await;
    let three = w.lines("three").await;
    w.later(1);
    w.ticks("tick").await;
    for place in [&one, &two, &three] {
        w.h.ack(place).await;
    }
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(taken(&runs[0]), ["one", "two", "three"]);
    running.stop().await.unwrap();
    w.check();
}

/// Roles refuses a whole request for one note that it cannot take.
#[tokio::test(start_paused = true)]
async fn a_note_that_roles_would_refuse_goes_alone() {
    let w = W::gathers(gathering()).await;
    let running = w.start().await;
    let mut empty = body();
    empty["lines"] = json!([]);
    let mut long = body();
    long["lines"][0]["line"] = json!("x".repeat(401));
    let places = [
        w.sends_lines("desk", "empty", empty).await,
        w.lines("one").await,
        w.sends_lines("desk", "long", long).await,
        w.lines("two").await,
    ];
    w.wait_with(&["empty", "one", "long", "two"]).await;
    w.later(1);
    w.ticks("tick").await;
    for place in &places {
        w.h.ack(place).await;
    }
    let turns: Vec<_> = w.roles.runs().iter().map(taken).collect();
    let expected = [vec!["empty"], vec!["one", "two"], vec!["long"]];
    assert_eq!(turns, expected);
    running.stop().await.unwrap();
    // The contract refuses two of the notes that the test sent.
    w.check_turns();
}

/// The note by itself is within the hub's limit, and the request of its turn is not.
#[tokio::test(start_paused = true)]
async fn a_note_with_no_room_in_a_request_is_shown_and_holds_back_no_other() {
    let mut rules = gathering();
    let ways = (0..60).map(|n| {
        let way = json!({"text":"x".repeat(200),"roles":["designer"]});
        (format!("way-{n}"), way)
    });
    rules["ways"] = json!(ways.collect::<BTreeMap<_, _>>());
    let mut w = W::gathers(rules).await;
    let running = w.start().await;
    let mut large = body();
    large["from"] = json!("x".repeat((1 << 20) - 8000));
    let large = w.sends_lines("desk", "large", large).await;
    let one = w.lines("one").await;
    let two = w.lines("two").await;
    w.wait_with(&["large", "one", "two"]).await;
    w.later(1);
    w.ticks("tick").await;
    w.h.ack(&one).await;
    w.h.ack(&two).await;
    w.beats(2).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(taken(&runs[0]), ["one", "two"]);
    assert!(!w.is_over(&large));
    let row = w.kept_back().await;
    assert!(
        row.contains("only a drop gets past it: large --at"),
        "{row}"
    );
    running.stop().await.unwrap();
    w.check();
}

/// The first turn died, and its bridge went. This inbox gives one of the notes alone: the
/// other went to another seat, as one that was moved here did. The hub holds the third no
/// longer.
#[tokio::test(start_paused = true)]
async fn a_turn_that_runs_again_has_its_notes_from_the_document() {
    let mut w = W::gathers(gathering()).await;
    let one = w.lines("one").await;
    w.sends_lines("elsewhere", "two", body()).await;
    let writer = w.h.p.connect(&w.h.p.identity("bridge"));
    let seat = json!({"kind":"control","name":"desk"});
    let died = format!("20261217T000000Z-{PLAYED_HOST}-desk-1");
    let again = json!([{"notes":["one","two","three"],"turn":died}]);
    let value = json!({"seat":seat,"asks":[],"topics":[],"turns":[],"again":again});
    writer.doc_create(SEAT, value).await.unwrap();
    let end = json!({"kind":"turn","turn":died,"at":"20261217T000000Z"});
    for id in ["one", "two"] {
        let note = json!({"note":id,"seat":seat,"end":end});
        writer.doc_create(&note_doc(id), note).await.unwrap();
    }
    let running = w.start().await;
    w.until(SEAT, |d| {
        d["turns"].as_array().is_some_and(|turns| !turns.is_empty())
    })
    .await;
    w.h.ack(&one).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(taken(&runs[0]), ["one", "two"]);
    assert!(w.h.doc(SEAT).await.get("again").is_none());
    assert_eq!(w.h.doc(&note_doc("two")).await["end"], end);
    // Their end was stated with the first turn.
    let stated = w.h.events("evt.bridge.note");
    assert!(stated.iter().all(|m| m.body["state"] != "ended"));
    running.stop().await.unwrap();
    w.check();
}

/// The bridge stops after a person ended the turn, and before its command did.
#[tokio::test(start_paused = true)]
async fn a_restart_runs_no_turn_again_that_a_person_ended() {
    let mut w = W::gathers(gathering()).await;
    w.roles.gate(1);
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    w.later(1);
    w.ticks("tick").await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    let turn = w.h.doc(SEAT).await["turn"]["id"].clone();
    w.end_turn(&turn).await;
    assert_eq!(w.h.doc(SEAT).await["turn"]["ended_by"], "operator");
    running.stop().await.unwrap();
    // The command may not have taken its slot before the stop.
    std::fs::write(w.roles.0.join("run.1"), "{}").unwrap();
    std::fs::remove_file(w.roles.0.join("gate.1")).unwrap();
    let running = w.start().await;
    w.h.ack(&one).await;
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);
    let failed = w.turns("failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].body["ending"], json!({"kind":"restart"}));
    assert!(w.h.doc(SEAT).await.get("again").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// A schedule can fire more often than the inbox is quiet for a beat.
#[tokio::test(start_paused = true)]
async fn ticks_that_come_soon_after_another_put_off_no_turn() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    w.later(1);
    for n in 0..4 {
        let id = format!("tick-{n}");
        let tick = w.tick(&id).await;
        w.h.ack(&tick).await;
        w.passes(&id).await;
        w.later(10_000);
    }
    w.h.ack(&one).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The end could not be kept, so it is not accepted before the document is repaired.
#[tokio::test(start_paused = true)]
async fn a_turn_of_a_held_seat_is_not_ended_until_that_can_be_kept() {
    let w = W::gathers(gathering()).await;
    w.roles.answers(dies());
    w.roles.gate(1);
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    w.later(1);
    w.ticks("tick").await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    let intact = w.h.doc(SEAT).await;
    let turn = intact["turn"]["id"].clone();
    w.amend(PLAYED_HOST, SEAT, |d| d["asks"] = json!("bad"))
        .await;
    w.later(31_000);
    let hub = w.h.p.connect("operator");
    let body = json!({"turn":turn,"decision":{"action":"end"},"reason":"enough"});
    let until = w.h.p.clock.now() + chrono::Duration::seconds(60);
    let asked = hub.request(Draft::new("req.bridge.run", body), until).await;
    let Answer::Reply(reply) = asked.unwrap() else {
        panic!("no answer")
    };
    assert_eq!(reply.body["state"], "refused", "{}", reply.body);

    w.amend(PLAYED_HOST, SEAT, |d| *d = intact.clone()).await;
    w.later(31_000);
    w.end_turn(&turn).await;
    assert_eq!(w.h.doc(SEAT).await["turn"]["ended_by"], "operator");
    w.roles.release(1).await;
    w.h.ack(&one).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(w.h.doc(SEAT).await.get("again").is_none());
    running.stop().await.unwrap();
    // The contract refuses the document that the test wrote.
    w.check_turns();
}

/// No note comes after the tick, so nothing shows that all from before it are here.
#[tokio::test(start_paused = true)]
async fn on_a_silent_hub_the_turn_begins_after_the_whole_wait() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    // Longer than that wait before the first tick, which has it all the same.
    w.beats(10).await;
    let tick = w.tick("tick").await;
    w.h.ack(&tick).await;
    w.beats(8).await;
    assert!(w.roles.runs().is_empty());
    w.beats(3).await;
    w.h.ack(&one).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The second note is from after the first tick. A turn on that one leaves it to the next,
/// as more from between the two ticks can still be on their way.
#[tokio::test(start_paused = true)]
async fn a_turn_takes_the_notes_from_before_the_tick_that_it_was_read_for() {
    let mut w = W::gathers(gathering()).await;
    let running = w.start().await;
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    w.later(1);
    let first = w.tick("first").await;
    w.h.ack(&first).await;
    w.later(1);
    let two = w.lines("two").await;
    w.has(&["two"]).await;
    w.later(1);
    let three = w.lines("three").await;
    w.later(1);
    w.ticks("second").await;
    for place in [&one, &two, &three] {
        w.h.ack(place).await;
    }
    let runs = w.roles.runs();
    let turns: Vec<_> = runs.iter().map(taken).collect();
    let expected = [vec!["one"], vec!["two", "three"]];
    assert_eq!(turns, expected);
    running.stop().await.unwrap();
    w.check();
}

/// The hub writes down that a person ended the turn, and the answer to that is lost.
#[tokio::test(start_paused = true)]
async fn an_end_that_was_kept_is_accepted_though_the_hubs_answer_is_lost() {
    let mut w = W::gathers(gathering()).await;
    w.roles.answers(dies());
    w.roles.gate(1);
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    let away = outage::Away::over(hub, true);
    away.at(|point, value| point == SEAT && value["turn"]["ended_by"].is_string());
    let (link, opts) = (std::sync::Arc::new(away.clone()), w.h.opts.clone());
    let running = Bridge::start(link, opts, w.h.p.clock.now(), None)
        .await
        .unwrap();
    let one = w.lines("one").await;
    w.wait_with(&["one"]).await;
    w.later(1);
    w.ticks("tick").await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    let turn = w.h.doc(SEAT).await["turn"]["id"].clone();
    let back = async {
        away.fails(1).await;
        away.back();
        w.later(2_000);
    };
    tokio::join!(w.end_turn(&turn), back);
    assert_eq!(w.h.doc(SEAT).await["turn"]["ended_by"], "operator");
    w.roles.release(1).await;
    w.h.ack(&one).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(w.h.doc(SEAT).await.get("again").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// A person drops the note of another repository between the write that starts the turn and
/// those of its notes' ends. The turn goes on with the others, and is about theirs.
#[tokio::test(start_paused = true)]
async fn a_turn_that_loses_a_note_as_it_begins_is_about_the_others() {
    use futures::FutureExt;
    let mut w = W::gathers(gathering()).await;
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    let away = outage::Away::over(hub.clone(), false);
    away.at(move |point, value| {
        let notes = value["turn"]["notes"].as_array();
        if point == SEAT && notes.is_some_and(|notes| notes.len() == 3) {
            let drop = json!({"note":"two","seat":{"kind":"control","name":"desk"},
                "end":{"kind":"drop","request":"r1"}});
            // The hub in memory answers at once. A later write finds it there.
            let _ = hub.doc_create(&note_doc("two"), drop).now_or_never();
        }
        false
    });
    let (link, opts) = (std::sync::Arc::new(away), w.h.opts.clone());
    let running = Bridge::start(link, opts, w.h.p.clock.now(), None)
        .await
        .unwrap();
    let mut places = Vec::new();
    for (id, repo) in [("one", "demo"), ("two", "other"), ("three", "demo")] {
        places.push(w.lines_of(id, repo).await);
    }
    w.wait_with(&["one", "two", "three"]).await;
    w.later(1);
    w.ticks("tick").await;
    for place in &places {
        w.h.ack(place).await;
    }
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(taken(&runs[0]), ["one", "three"]);
    let events = w.h.events("evt.bridge.turn");
    assert_eq!(events.len(), 2);
    for event in events {
        assert_eq!(event.body["notes"].as_array().unwrap().len(), 2);
        let about = event.env.about.as_ref();
        let repo = about.and_then(|about| about.repo.as_deref());
        assert_eq!(repo, Some("demo"), "{}", event.body["phase"]);
    }
    running.stop().await.unwrap();
    w.check();
}
