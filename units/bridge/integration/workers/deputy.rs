//! The deputy's seat: the section of the rules makes it, each turn has a binding and a
//! session of its own, and a note with no account waits. Scripts play `roles` and the seat
//! adaptors, and [`reads`] and the coordinator's document play the accounts.
use super::*;

const DEPUTY: &str = "doc.bridge.seat.control.deputy";
const ACCOUNTS: &str = "doc.coordinator.accounts";
const CHAT: &str = "c-39590001";
const OTHER: &str = "c-39590002";

/// Two codex accounts for the model of the default, and a claude one for the other.
fn chat_rules() -> Value {
    let mut rules = rules(json!([]));
    for (name, runtime) in [("spare", "codex"), ("other", "claude")] {
        rules["accounts"][name] = json!({"host":PLAYED_HOST,"user":own(),"runtime":runtime});
    }
    rules["models"]["model-b"] = json!({"family":"claude"});
    rules["deputy"] = json!({"host":PLAYED_HOST,"default":"quick","models":{
        "quick":{"model":"model-a","accounts":["login","spare"]},
        "deep":{"model":"model-b","accounts":["other"],"effort":"high"}}});
    rules
}

async fn chat(rules: Value) -> W {
    let mut w = W::new().await;
    let spare = w.h.opts.logins["login"].clone();
    w.h.opts.logins.insert("spare".into(), spare);
    w.h.change(rules).await;
    w.roles.answers(quiet());
    w
}

fn thread_record(id: &str) -> Value {
    json!({"id":id,"kind":"conversation","title":"The cadence","state":"open","seat":"deputy",
        "created_at":"20261217T090000Z","updated_at":"20261217T090000Z","seq":1,
        "messages":[{"sender":"owner","at":"20261217T090000Z","body":"Go on?"}]})
}

/// A message of the deputy in the thread, as `roles` gives it.
fn message(text: &str) -> Value {
    json!({"kind":"evt.roles.question","about":{"ask":CHAT},
        "body":{"type":"message","text":text}})
}

fn dies() -> Value {
    failed(json!({}))
}

/// The accounts that the coordinator says are spent, each with when that ends.
fn spent(accounts: &[(&str, &str, &str)]) -> Value {
    let rows: serde_json::Map<String, Value> = accounts
        .iter()
        .map(|(name, model, until)| {
            let said = json!({"open":false,"cause":"spent","until":until,
                "detail":"all week is spent","workers":0});
            let mut row = said.clone();
            row["host"] = json!(PLAYED_HOST);
            row["runtime"] = json!("codex");
            row["models"] = json!({*model:said});
            ((*name).to_owned(), row)
        })
        .collect();
    json!({"at":"20261217T000000Z","accounts":rows})
}

impl W {
    /// The owner's words in a thread, with the row of the menu where one was picked.
    async fn said(&self, id: &str, thread: &str, model: Option<&str>) -> Place {
        let mut body = json!({"text":"[owner] Go on?","thread":thread,"message":id});
        if let Some(model) = model {
            body["model"] = json!(model);
        }
        let about = kit::About {
            ask: Some(thread.into()),
            ..demo()
        };
        let note = Draft::new("note.said", body).id(id).about(about);
        let hub = self.h.p.connect("owner");
        hub.send_note("deputy", note).await.unwrap().place
    }

    async fn accounts(&self, value: Value) {
        let hub = self.h.p.connect("coordinator");
        match hub.doc_get(ACCOUNTS).await.unwrap() {
            Some(doc) => hub.doc_update(ACCOUNTS, value, doc.revision).await,
            None => hub.doc_create(ACCOUNTS, value).await,
        }
        .unwrap();
    }

    fn acked(&self, place: &Place) -> bool {
        self.h.p.hub.events(place).contains(&Ev::Ack)
    }

    /// A stamp some hours from now.
    fn hours(&self, n: i64) -> String {
        kit::clock::utc_stamp(self.h.p.clock.now() + chrono::Duration::hours(n))
    }

    /// The seat's document lists what these notes wait for.
    async fn waits(&self, notes: &[&str]) -> Value {
        let doc = self
            .until(DEPUTY, |d| d["waits"][0]["notes"] == json!(notes))
            .await;
        doc["waits"][0].clone()
    }

    async fn seat_is(&self, state: &str) {
        self.h
            .p
            .hub
            .until(|hub| {
                let seats = messages(hub, "evt.bridge.seat");
                let last = seats.iter().rev().find(|m| m.body["role"] == "deputy");
                last.is_some_and(|m| m.body["state"] == state)
            })
            .await;
    }

    /// The statements that a note of the deputy is over unanswered.
    fn unanswered(&self) -> Vec<Value> {
        let notes = self.h.events("evt.bridge.note").into_iter();
        let of_turn = notes.filter(|m| m.body["end"] == "turn");
        of_turn
            .filter(|m| m.body.get("reason").is_some())
            .map(|m| m.body)
            .collect()
    }

    /// Stop the bridge while run 1 is held, and start it again.
    async fn cut(&self, running: Running) -> Running {
        running.stop().await.unwrap();
        // The command may not have taken its slot before the stop.
        std::fs::write(self.roles.0.join("run.1"), "{}").unwrap();
        std::fs::remove_file(self.roles.0.join("hold.1")).unwrap();
        self.start().await
    }
}

/// Point 1, 2, 3, 5 and 7, with a change of the menu between two notes.
#[tokio::test(start_paused = true)]
async fn each_note_has_a_turn_with_its_own_binding_and_session() {
    let mut w = chat(chat_rules()).await;
    let owner = w.h.p.connect("owner");
    let name = format!("doc.owner.thread.{CHAT}");
    let record = thread_record(CHAT);
    let revision = owner.doc_create(&name, record.clone()).await.unwrap();
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.ack(&first).await;
    let second = w.said("second", CHAT, Some("deep")).await;
    w.h.ack(&second).await;
    // The menu loses that row, and its default has another account first.
    let mut changed = chat_rules();
    changed["deputy"]["models"] = json!({"quick":{"model":"model-a","accounts":["spare"]}});
    w.h.change(changed).await;
    let third = w.said("third", OTHER, Some("deep")).await;
    w.h.ack(&third).await;
    w.until(DEPUTY, |d| {
        d["turns"][0]["body"]["notes"][0]["id"] == "third"
            && d.get("turn").is_none()
            && d.get("sessions").is_none()
    })
    .await;

    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["first", "second", "third"]);
    let of = |run: &Value| {
        let b = &run["binding"];
        ["account", "model", "family", "effort"].map(|key| b[key].clone())
    };
    let row = |a: &str, m: &str, f: &str| [json!(a), json!(m), json!(f), Value::Null];
    assert_eq!(of(&runs[0]), row("login", "model-a", "gpt"));
    let [account, model, family, _] = row("other", "model-b", "claude");
    assert_eq!(of(&runs[1]), [account, model, family, json!("high")]);
    assert_eq!(of(&runs[2]), row("spare", "model-a", "gpt"));
    for run in &runs {
        assert_eq!(run["seat"], json!({"kind":"control","name":"deputy"}));
        assert_eq!(run["role"], "deputy");
        for absent in ["topic", "topics", "handoff", "thread", "history"] {
            assert!(run.get(absent).is_none(), "{absent}");
        }
        assert!(run["binding"].get("session").is_none());
    }
    assert_eq!(
        runs[0]["owner_thread"],
        json!({"revision":revision.0,"record":record})
    );
    // Its thread has no record here.
    assert!(runs[2].get("owner_thread").is_none());

    // One turn at a time, and each session is forgotten before the next one.
    let deputy: Vec<_> =
        w.h.events("evt.bridge.turn")
            .into_iter()
            .map(|m| m.body)
            .collect();
    assert!(runs[0].get("since").is_none());
    for n in [1, 2] {
        assert_eq!(runs[n]["since"], deputy[2 * (n - 1)]["started_at"]);
    }
    let phases: Vec<_> = deputy.iter().map(|b| b["phase"].clone()).collect();
    assert_eq!(phases, ["started", "ended"].repeat(3));
    let accounts: Vec<_> = deputy.iter().map(|b| b["account"].clone()).collect();
    assert_eq!(
        accounts,
        ["login", "login", "other", "other", "spare", "spare"]
    );
    let forgotten: Vec<_> = w.adaptor.runs();
    let seat = json!({"kind":"control","name":"deputy"});
    let expected = ["login", "other", "spare"]
        .map(|account| json!({"account":account,"binding":{"seat":seat,"number":1}}));
    assert_eq!(forgotten, expected);
    let writes = w.h.p.hub.writes();
    assert!(!writes.iter().any(|write| {
        write.name.contains("topic.deputy") || write.name.contains("handoff.control.deputy")
    }));
    running.stop().await.unwrap();
    w.check();
}

/// The notifier's wake has a turn as the owner's words have, on the menu's default, and the
/// lines of the deputy's role with it. Another seat takes none, and neither does the deputy
/// from another sender (hgl-ai#3985).
#[tokio::test(start_paused = true)]
async fn a_wake_starts_a_turn_of_the_deputy_alone() {
    let mut rules = chat_rules();
    rules["ways"] = json!({"short":{"text":"Short.","roles":["deputy"]}});
    let mut w = chat(rules).await;
    let running = w.start().await;
    let send = async |from: &str, to: &str, id: &str| {
        let hub = w.h.p.connect(from);
        let note = Draft::new("note.wake", wake()).id(id);
        hub.send_note(to, note).await.unwrap().place
    };
    for (from, to, id) in [("notifier", "desk", "astray"), ("owner", "deputy", "false")] {
        let place = send(from, to, id).await;
        w.h.p
            .hub
            .until(|hub| hub.events(&place).contains(&Ev::Term))
            .await;
    }
    let woken = send("notifier", "deputy", "wake").await;
    w.h.ack(&woken).await;
    let said = w.said("said", CHAT, None).await;
    w.h.ack(&said).await;
    let desk = w.h.send("desk").await;
    w.h.ack(&desk).await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["wake", "said", "desk"]);
    assert_eq!(runs[0]["notes"][0]["note"]["body"], wake());
    assert_eq!(runs[0]["binding"]["account"], "login");
    assert!(runs[0].get("owner_thread").is_none());
    // Each turn of the deputy has a new session, so nothing changed in it.
    for run in &runs[..2] {
        assert_eq!(
            run["ways"]["lines"],
            json!([{"id":"short","text":"Short."}])
        );
        assert!(run["ways"].get("since").is_none());
    }
    assert!(runs[2].get("ways").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// The thread of a wake need not be there. Its message has what unit owner opens it with, and
/// the turn after it, on the owner's words, has none of that.
#[tokio::test(start_paused = true)]
async fn a_message_of_a_wakes_turn_has_the_wakes_title_and_issue() {
    let mut w = chat(chat_rules()).await;
    let mut answer = quiet();
    answer["messages"] = json!([message("Look.")]);
    w.roles.answers(answer);
    let running = w.start().await;
    let about = kit::About {
        ask: Some(CHAT.into()),
        ..demo()
    };
    let note = Draft::new("note.wake", wake()).id("wake").about(about);
    let hub = w.h.p.connect("notifier");
    let woken = hub.send_note("deputy", note).await.unwrap().place;
    w.h.ack(&woken).await;
    let said = w.said("said", CHAT, None).await;
    w.h.ack(&said).await;
    let sent = w.h.events("evt.roles.question");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body["note"], "wake");
    assert_eq!(sent[0].body["title"], wake()["event"]["title"]);
    assert_eq!(sent[0].body["issue"], "demo#12");
    assert_eq!(sent[1].body["note"], "said");
    assert!(sent[1].body.get("title").is_none() && sent[1].body.get("issue").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// A `deliver` that waits on a wake is answered before that goes, and one that is over already
/// is not stated again.
#[tokio::test(start_paused = true)]
async fn a_wake_that_goes_leaves_no_override_open_and_no_second_end() {
    let mut w = chat(chat_rules()).await;
    let writer = w.h.p.connect(&w.h.p.identity("bridge"));
    let seat = json!({"kind":"control","name":"desk"});
    let turn = format!("20261217T000000Z-{PLAYED_HOST}-desk-1");
    let asked = json!({"note":"asked","seat":seat,
        "overrides":[{"request":"r1","way":"deliver"}]});
    let over = json!({"note":"over","seat":seat,
        "end":{"kind":"turn","turn":turn,"at":"20261217T000000Z"}});
    // Given up while the deputy was another seat. A stop came before that was stated.
    let gone = json!({"note":"gone","seat":{"kind":"control","name":"deputy"},
        "given_up":{"at":"20261217T000000Z","why":"why"}});
    for (id, doc) in [("asked", &asked), ("over", &over), ("gone", &gone)] {
        let name = format!("doc.bridge.note.{id}");
        writer.doc_create(&name, doc.clone()).await.unwrap();
    }
    let running = w.start().await;
    let hub = w.h.p.connect("notifier");
    for (to, id, end) in [
        ("desk", "asked", Ev::Term),
        ("desk", "over", Ev::Ack),
        ("deputy", "gone", Ev::Term),
    ] {
        let note = Draft::new("note.wake", wake()).id(id);
        let place = hub.send_note(to, note).await.unwrap().place;
        w.h.p
            .hub
            .until(|hub| hub.events(&place).contains(&end))
            .await;
    }
    let doc = w.h.doc("doc.bridge.note.asked").await;
    assert_eq!(doc["overrides"][0]["outcome"], "refused");
    assert_eq!(w.h.doc("doc.bridge.note.over").await, over);
    let mut ended = w.h.events("evt.bridge.note");
    ended.retain(|m| m.body["state"] == "ended");
    let ended: Vec<_> = ended.iter().map(|m| m.body["note"].clone()).collect();
    assert_eq!(ended, ["asked", "gone"]);
    assert!(w.roles.runs().is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// A wake waits at the deputy, and the rules give the deputy another name and its old one to
/// a designer. The designer has no turn on it.
#[tokio::test(start_paused = true)]
async fn a_wake_that_waits_is_given_up_where_the_seat_is_the_deputys_no_more() {
    let mut w = chat(chat_rules()).await;
    let late = w.hours(5);
    let both = [
        ("login", "model-a", late.as_str()),
        ("spare", "model-a", late.as_str()),
    ];
    w.accounts(spent(&both)).await;
    let running = w.start().await;
    let hub = w.h.p.connect("notifier");
    let note = Draft::new("note.wake", wake()).id("wake");
    let woken = hub.send_note("deputy", note).await.unwrap().place;
    w.waits(&["wake"]).await;
    let mut rules = chat_rules();
    rules["deputy"]["name"] = json!("chat");
    let row = json!({"name":"deputy","role":"designer","model":"model-a","account":"login"});
    rules["seat"].as_array_mut().unwrap().push(row);
    w.h.change(rules).await;
    w.h.p
        .hub
        .until(|hub| hub.events(&woken).contains(&Ev::Term))
        .await;
    let hub = w.h.p.connect("coordinator");
    let note = Draft::new("note.assign", json!({"text":"work"})).id("work");
    let work = hub.send_note("deputy", note).await.unwrap().place;
    w.h.ack(&work).await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["work"]);
    assert_eq!(runs[0]["role"], "designer");
    let mut stated = w.h.events("evt.bridge.note");
    stated.retain(|m| m.body["note"] == "wake");
    let states: Vec<_> = stated.iter().map(|m| m.body["state"].clone()).collect();
    assert_eq!(states, ["taken", "ended"]);
    assert_eq!(stated[1].body["end"], "drop");
    running.stop().await.unwrap();
    w.check();
}

/// Points 3 and 4: the first account is spent and the second free, then none is.
#[tokio::test(start_paused = true)]
async fn a_note_takes_the_next_account_and_waits_where_none_is_free() {
    let mut w = chat(chat_rules()).await;
    let (soon, late) = (w.hours(2), w.hours(5));
    w.accounts(spent(&[("login", "model-a", late.as_str())]))
        .await;
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.ack(&first).await;
    assert_eq!(w.roles.runs()[0]["binding"]["account"], "spare");

    let both = [
        ("login", "model-a", late.as_str()),
        ("spare", "model-a", soon.as_str()),
    ];
    w.accounts(spent(&both)).await;
    let waits = w.said("waits", CHAT, None).await;
    let row = w.waits(&["waits"]).await;
    assert_eq!(row["model"], "quick");
    assert_eq!(row["until"], soon.as_str());
    assert_eq!(row["spent"], true);
    let why = row["for"].as_str().unwrap();
    assert!(why.contains("login login: ") && why.contains("login spare: "));
    w.seat_is("limited").await;
    // The notes keep their order, over all threads.
    let behind = w.said("behind", OTHER, None).await;
    w.waits(&["waits", "behind"]).await;
    w.beats(1).await;
    assert!(!w.acked(&waits) && !w.acked(&behind));

    // It goes on by itself.
    w.accounts(spent(&[("login", "model-a", late.as_str())]))
        .await;
    w.beats(1).await;
    w.h.ack(&waits).await;
    w.h.ack(&behind).await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["first", "waits", "behind"]);
    assert_eq!(runs[1]["binding"]["account"], "spare");
    w.until(DEPUTY, |d| d.get("waits").is_none()).await;
    running.stop().await.unwrap();
    w.check();
}

/// The last later note of its thread that names a model decides, and the notes run in their
/// order. One that names none picks nothing, and neither does one of another thread.
#[tokio::test(start_paused = true)]
async fn a_waiting_note_goes_on_with_the_model_that_a_later_one_names() {
    let mut w = chat(chat_rules()).await;
    let late = w.hours(5);
    let both = [
        ("login", "model-a", late.as_str()),
        ("spare", "model-a", late.as_str()),
    ];
    w.accounts(spent(&both)).await;
    let running = w.start().await;
    let first = w.said("first", CHAT, Some("quick")).await;
    w.waits(&["first"]).await;
    let behind = |d: &Value| d["waits"][1]["notes"] == json!(["other"]);
    let other = w.said("other", OTHER, Some("deep")).await;
    w.until(DEPUTY, behind).await;
    w.beats(1).await;
    assert!(!w.acked(&first) && !w.acked(&other));
    let second = w.said("second", CHAT, Some("deep")).await;
    w.h.ack(&first).await;
    w.h.ack(&other).await;
    w.h.ack(&second).await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["first", "other", "second"]);
    for run in &runs {
        assert_eq!(run["binding"]["account"], "other");
    }

    // Now the default is free and the other is not.
    w.accounts(spent(&[("other", "model-b", late.as_str())]))
        .await;
    let third = w.said("third", CHAT, Some("deep")).await;
    w.waits(&["third"]).await;
    let fourth = w.said("fourth", CHAT, None).await;
    let behind = |d: &Value| d["waits"][1]["notes"] == json!(["fourth"]);
    let doc = w.until(DEPUTY, behind).await;
    assert_eq!(doc["waits"][1]["for"], "a note before it waits");
    w.beats(1).await;
    assert!(!w.acked(&third) && !w.acked(&fourth));
    let fifth = w.said("fifth", CHAT, Some("quick")).await;
    for place in [&third, &fourth, &fifth] {
        w.h.ack(place).await;
    }
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs)[3..], ["third", "fourth", "fifth"]);
    assert_eq!(runs[3]["binding"]["account"], "login");
    running.stop().await.unwrap();
    w.check();
}

/// A note whose document cannot be read keeps its place until that is repaired, or until the
/// note is dropped.
#[tokio::test(start_paused = true)]
async fn the_notes_behind_one_that_cannot_be_read_wait_for_it() {
    let w = chat(chat_rules()).await;
    let writer = w.h.p.connect(&w.h.p.identity("bridge"));
    let running = w.start().await;
    let seat = json!({"kind":"control","name":"deputy"});
    let dropped = json!({"kind":"drop","request":"drop-it"});
    for (one, two, end) in [("bad", "good", None), ("gone", "last", Some(dropped))] {
        let name = format!("doc.bridge.note.{one}");
        writer.doc_create(&name, json!({"note":one})).await.unwrap();
        let first = w.said(one, CHAT, None).await;
        let row = w.waits(&[one]).await;
        assert!(row["for"].as_str().unwrap().contains("cannot be read"));
        let second = w.said(two, OTHER, None).await;
        let behind = |d: &Value| d["waits"][1]["notes"] == json!([two]);
        w.until(DEPUTY, behind).await;
        w.beats(1).await;
        assert!(!w.acked(&first) && !w.acked(&second));
        let mut mended = json!({"note":one,"seat":seat});
        if let Some(end) = end {
            mended["end"] = end;
        }
        w.amend(PLAYED_HOST, &name, |d| *d = mended).await;
        w.beats(1).await;
        w.h.ack(&first).await;
        w.h.ack(&second).await;
    }
    assert_eq!(notes_of(&w.roles.runs()), ["bad", "good", "last"]);
    running.stop().await.unwrap();
    // The contract refuses the documents that the test wrote, so only the turns are checked.
    w.check_turns();
}

/// The bridge's own reading counts too, with no word of the coordinator.
#[tokio::test(start_paused = true)]
async fn an_account_that_is_signed_out_is_passed_over() {
    let mut w = chat(chat_rules()).await;
    let signed_out = json!({"error":"private words","code":"not-signed-in"});
    let file = w.h.opts.data_dir.join("usage.login");
    std::fs::write(file, signed_out.to_string()).unwrap();
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.ack(&first).await;
    assert_eq!(w.roles.runs()[0]["binding"]["account"], "spare");
    running.stop().await.unwrap();
    w.check();
}

/// Point 5: while the session of the turn before is there, its account takes no turn.
#[tokio::test(start_paused = true)]
async fn an_account_whose_session_is_not_forgotten_takes_no_turn() {
    let mut rules = chat_rules();
    rules["deputy"]["models"]["quick"]["accounts"] = json!(["login"]);
    let mut w = chat(rules).await;
    w.adaptor.answer(1, json!("not an answer"));
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.ack(&first).await;
    let second = w.said("second", CHAT, None).await;
    let row = w.waits(&["second"]).await;
    let why = row["for"].as_str().unwrap();
    assert!(why.contains("the last session is not forgotten"), "{why}");
    assert!(!w.acked(&second));
    assert_eq!((w.roles.runs().len(), w.adaptor.runs().len()), (1, 1));
    // The next beat asks again.
    w.beats(1).await;
    w.h.ack(&second).await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["first", "second"]);
    assert!(w.adaptor.runs().len() >= 2);
    running.stop().await.unwrap();
    w.check();
}

/// Point 6.
#[tokio::test(start_paused = true)]
async fn a_fleet_hold_leaves_the_deputy_and_one_that_names_it_does_not() {
    let hold = |covers: Value| {
        let mut rules = chat_rules();
        rules["dispatch_hold"]["holds"] = json!([{"id":7,"by":"operator","reason":"maintenance",
            "at":"20261217T000000Z","covers":covers}]);
        rules
    };
    let mut w = chat(hold(json!({"kind":"fleet"}))).await;
    let running = w.start().await;
    let desk = w.h.send("desk").await;
    let first = w.said("first", CHAT, None).await;
    w.h.ack(&first).await;
    assert!(!w.acked(&desk));

    let seat = json!({"kind":"control","name":"deputy"});
    w.h.change(hold(json!({"kind":"seat","seat":seat}))).await;
    w.h.ack(&desk).await;
    let held = w.said("held", CHAT, None).await;
    let row = w.waits(&["held"]).await;
    assert_eq!(row["for"], "held by hold 7 (maintenance)");
    w.seat_is("held").await;
    assert!(!w.acked(&held));
    w.h.change(chat_rules()).await;
    w.h.ack(&held).await;
    running.stop().await.unwrap();
    w.check();
}

/// Point 8: it had published nothing.
#[tokio::test(start_paused = true)]
async fn a_turn_that_dies_in_silence_runs_once_more() {
    let mut w = chat(chat_rules()).await;
    w.roles.answer(1, dies());
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.ack(&first).await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["first", "first"]);
    assert_ne!(runs[0]["turn_id"], runs[1]["turn_id"]);
    assert_eq!((w.turns("failed").len(), w.turns("ended").len()), (1, 1));
    // The seat's last turn is the one that died.
    let died = w.turns("failed").remove(0).body;
    assert!(runs[0].get("since").is_none());
    assert_eq!(runs[1]["since"], died["started_at"]);
    // The note has the one end that its first turn wrote.
    let note = w.h.doc("doc.bridge.note.first").await;
    assert_eq!(note["end"]["turn"], runs[0]["turn_id"]);
    // And is stated to have it once.
    let mut stated = w.h.events("evt.bridge.note");
    stated.retain(|m| m.body["state"] == "ended");
    assert_eq!(stated.len(), 1);
    assert_eq!(stated[0].body["turn"], runs[0]["turn_id"]);
    let doc = w.h.doc(DEPUTY).await;
    assert!(doc.get("again").is_none() && w.unanswered().is_empty());
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_dies_twice_or_after_it_spoke_is_stated() {
    for (answers, runs, why) in [
        (dies(), 2, "died twice"),
        (
            {
                let mut spoke = dies();
                spoke["messages"] = json!([message("Yes.")]);
                spoke
            },
            1,
            "after it had published",
        ),
    ] {
        let mut w = chat(chat_rules()).await;
        w.roles.answers(answers);
        let running = w.start().await;
        let first = w.said("first", CHAT, None).await;
        w.h.ack(&first).await;
        let ran = w.roles.runs();
        assert_eq!(ran.len(), runs, "{why}");
        let stated = w.unanswered();
        assert_eq!(stated.len(), 1, "{why}");
        assert_eq!(stated[0]["note"], "first");
        assert!(stated[0]["reason"].as_str().unwrap().contains(why));
        // The second turn's start states no second note end beside the #3959 `died` notice.
        let mut ended = w.h.events("evt.bridge.note");
        ended.retain(|m| m.body["state"] == "ended" && m.body.get("reason").is_none());
        assert_eq!(ended.len(), 1, "{why}");
        assert_eq!(ended[0].body["turn"], ran[0]["turn_id"], "{why}");
        let doc = w.h.doc(DEPUTY).await;
        // A control seat keeps its newest end alone.
        assert_eq!(doc["turns"][0]["died"], stated[0]);
        assert!(doc.get("again").is_none());
        // The seat goes on with the next note.
        w.roles.answers(quiet());
        let next = w.said("next", CHAT, None).await;
        w.h.ack(&next).await;
        running.stop().await.unwrap();
        w.check();
    }
}

/// The bridge alone names the note that a message answers. One that the role names goes
/// nowhere, so the turn that dies of it has published nothing.
#[tokio::test(start_paused = true)]
async fn a_message_names_the_note_of_its_turn_by_the_bridges_word() {
    let mut w = chat(chat_rules()).await;
    let mut claims = message("Yes.");
    claims["body"]["note"] = json!("another");
    let mut answer = quiet();
    answer["messages"] = json!([claims]);
    w.roles.answer(1, answer.clone());
    answer["messages"] = json!([message("Yes.")]);
    w.roles.answers(answer);
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.ack(&first).await;
    assert_eq!(w.roles.runs().len(), 2);
    let sent = w.h.events("evt.roles.question");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["note"], "first");
    assert!(w.unanswered().is_empty());
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_restart_before_the_turn_spoke_runs_it_again() {
    let mut w = chat(chat_rules()).await;
    w.roles.hold(1);
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    let running = w.cut(running).await;
    w.h.ack(&first).await;
    let failed = w.turns("failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].body["ending"], json!({"kind":"restart"}));
    let ended = w.turns("ended");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].body["notes"][0]["id"], "first");
    assert!(w.unanswered().is_empty());
    let mut stated = w.h.events("evt.bridge.note");
    stated.retain(|m| m.body["state"] == "ended");
    assert_eq!(stated.len(), 1);
    assert_eq!(stated[0].body["turn"], failed[0].body["id"]);
    // The session of the turn that was cut is forgotten before the next one.
    assert!(!w.adaptor.runs().is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// The same where the turn's record cannot be read either: the operator's `seat-renew` gives
/// the turn its end, and its note is still owed.
#[tokio::test(start_paused = true)]
async fn a_renewal_before_the_turn_spoke_runs_its_note_again() {
    let w = chat(chat_rules()).await;
    w.roles.hold(1);
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();
    std::fs::write(w.roles.0.join("run.1"), "{}").unwrap();
    std::fs::remove_file(w.roles.0.join("hold.1")).unwrap();
    w.amend(PLAYED_HOST, DEPUTY, |d| d["turn"]["started_at"] = json!(5))
        .await;
    let bad = w.h.p.connect(&w.h.p.identity("bridge"));
    let bad = bad.doc_get(DEPUTY).await.unwrap().unwrap().revision;
    let running = w.start().await;
    let item = json!({"id":"control.deputy","at":bad.0,"host":PLAYED_HOST});
    let record = ways::done(&w.h, "r1", ways::override_of("seat-renew", item)).await;
    assert_eq!(record["after"]["renewed"]["lost"], json!(["turn"]));
    assert_eq!(record["after"]["renewed"]["turns_whole"], true);
    w.beats(1).await;
    w.h.ack(&first).await;
    let failed = w.turns("failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].body["ending"], json!({"kind":"restart"}));
    let ended = w.turns("ended");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].body["notes"][0]["id"], "first");
    assert!(w.unanswered().is_empty());
    running.stop().await.unwrap();
}

/// The bridge stops after a person ended the turn, and before its command did.
#[tokio::test(start_paused = true)]
async fn a_restart_runs_no_turn_again_that_a_person_ended() {
    let mut w = chat(chat_rules()).await;
    w.roles.gate(1);
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    let turn = w.h.doc(DEPUTY).await["turn"]["id"].clone();
    w.end_turn(&turn).await;
    assert_eq!(w.h.doc(DEPUTY).await["turn"]["ended_by"], "operator");
    running.stop().await.unwrap();
    // The command may not have taken its slot before the stop.
    std::fs::write(w.roles.0.join("run.1"), "{}").unwrap();
    std::fs::remove_file(w.roles.0.join("gate.1")).unwrap();
    let running = w.start().await;
    w.h.ack(&first).await;
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);
    let failed = w.turns("failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].body["ending"], json!({"kind":"restart"}));
    assert!(w.turns("ended").is_empty());
    let doc = w.h.doc(DEPUTY).await;
    assert!(doc.get("again").is_none() && w.unanswered().is_empty());
    running.stop().await.unwrap();
    w.check();
}
/// The second turn is on a note of another thread, and proposes in the first one's.
#[tokio::test(start_paused = true)]
async fn a_proposal_goes_out_with_the_note_and_in_the_thread_of_its_turn() {
    let mut w = chat(chat_rules()).await;
    let proposal = |id: &str| {
        json!({"kind":"evt.roles.proposed","about":{"ask":CHAT},
            "body":{"id":id,"act":"decision","sentence":"Record it.","line":"Daily.",
                "message":"first"}})
    };
    w.roles.sends(1, proposal("one"));
    w.roles.sends(2, proposal("two"));
    let running = w.start().await;
    for (id, thread) in [("first", CHAT), ("second", OTHER)] {
        let place = w.said(id, thread, None).await;
        w.h.ack(&place).await;
    }
    assert_eq!(notes_of(&w.roles.runs()), ["first", "second"]);
    let sent = w.h.events("evt.roles.proposed");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["id"], "one");
    assert_eq!(sent[0].body["note"], "first");
    assert_eq!(sent[0].env.role.as_deref(), Some("deputy"));
    let about = sent[0].env.about.as_ref().unwrap();
    assert_eq!(about.ask.as_deref(), Some(CHAT));
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_restart_after_the_turn_spoke_ends_its_note() {
    let mut w = chat(chat_rules()).await;
    w.roles.hold(1);
    w.roles.sends(1, message("Yes."));
    let running = w.start().await;
    let first = w.said("first", CHAT, None).await;
    w.h.until_without_crash(|hub| !messages(hub, "evt.roles.question").is_empty())
        .await;
    let running = w.cut(running).await;
    w.h.ack(&first).await;
    assert!(w.turns("ended").is_empty());
    assert_eq!(w.turns("failed").len(), 1);
    assert_eq!(w.h.events("evt.roles.question").len(), 1);
    let stated = w.unanswered();
    assert_eq!(stated.len(), 1);
    let why = stated[0]["reason"].as_str().unwrap();
    assert!(why.contains("after it had published"), "{why}");
    running.stop().await.unwrap();
    w.check();
}

/// A stop came between the draft of the message and its publication, and the section went
/// meanwhile. No seat is served, and the draft and what follows it go out all the same.
#[tokio::test(start_paused = true)]
async fn a_seat_that_is_gone_still_states_that_its_turn_died() {
    let mut w = chat(chat_rules()).await;
    w.roles.hold(1);
    let running = w.start().await;
    w.said("first", CHAT, None).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();
    w.amend(PLAYED_HOST, DEPUTY, |d| {
        let mut draft = message("Yes.");
        draft["body"]["note"] = json!("first");
        draft["id"] = json!("draft");
        draft["v"] = json!(1);
        draft["turn"] = d["turn"]["id"].clone();
        draft["sender"] = json!(format!("bridge.{PLAYED_HOST}"));
        draft["role"] = json!("deputy");
        d["events"] = json!([draft]);
        d["turn"]["spoke"] = json!(["draft"]);
    })
    .await;
    w.h.change(worker_rules()).await;
    let running = w.start().await;
    let told = |d: &Value| {
        d.get("serving").is_none()
            && d["turns"][0].get("died").is_some()
            && d["turns"][0].get("untold").is_none()
    };
    w.until(DEPUTY, told).await;
    assert_eq!(w.h.events("evt.roles.question").len(), 1);
    assert_eq!(w.turns("failed").len(), 1);
    let stated = w.unanswered();
    assert_eq!(stated.len(), 1);
    let why = stated[0]["reason"].as_str().unwrap();
    assert!(why.contains("after it had published"), "{why}");
    let doc = w.h.doc(DEPUTY).await;
    assert_eq!(doc["turns"][0]["died"], stated[0]);
    assert!(doc.get("undecided").is_none());
    running.stop().await.unwrap();
    w.check();
}

/// The seat was retired, and its last draft went out. Stops came before what follows was
/// decided, or before that was stated. Nothing but the journal says whose it is then. The
/// session that its turn left is forgotten too.
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_retirement_leaves_nothing_open() {
    for decided in [false, true] {
        let mut w = chat(worker_rules()).await;
        let id = format!("20261217T000000Z-{PLAYED_HOST}-deputy-1");
        let seat = json!({"kind":"control","name":"deputy"});
        let end = json!({"phase":"failed","id":id,"host":PLAYED_HOST,"seat":seat,
            "role":"deputy","family":"gpt","can_write":false,"notes":[{"id":"one"}],
            "started_at":"20261217T000000Z","ended_at":"20261217T000000Z","duration_ms":0,
            "outcome":"failed","ending":{"kind":"restart"}});
        let notice = json!({"note":"one","seat":seat,"kind":"note.said","sender":"owner",
            "state":"ended","end":"turn","turn":id,"reason":"why"});
        let session = json!({"host":PLAYED_HOST,"account":"login","runtime":"codex"});
        let mut value = json!({"seat":seat,"asks":[],"topics":[],"sessions":[session],
            "turns":[{"id":"end","body":end,"model_ran":false,"published":true}]});
        if decided {
            value["turns"][0]["died"] = notice.clone();
            value["turns"][0]["untold"] = json!(true);
        } else {
            value["undecided"] =
                json!([{"note":"one","turn":id,"events":["sent"],"notice":notice}]);
        }
        let writer = w.h.p.connect(&w.h.p.identity("bridge"));
        writer.doc_create(DEPUTY, value).await.unwrap();
        let journal = json!({"retirement":{"host":PLAYED_HOST,"revision":0}});
        let name = "doc.bridge.recovery.deputy";
        writer.doc_create(name, journal).await.unwrap();

        let running = w.start().await;
        w.until(DEPUTY, |d| {
            d["turns"][0].get("died").is_some()
                && d["turns"][0].get("untold").is_none()
                && d.get("undecided").is_none()
                && d.get("sessions").is_none()
        })
        .await;
        assert_eq!(w.unanswered(), [notice]);
        // The end was confirmed before, and is not stated again.
        assert!(w.turns("failed").is_empty());
        let forgotten = json!({"account":"login","binding":{"seat":seat,"number":1}});
        assert_eq!(w.adaptor.runs(), [forgotten]);
        assert!(w.h.doc(DEPUTY).await.get("serving").is_none());
        running.stop().await.unwrap();
        w.check();
    }
}

/// Another seat's document is under the deputy's key. Its session is not ended in the
/// deputy's name, until the document is repaired.
#[tokio::test(start_paused = true)]
async fn another_seats_document_ends_no_session() {
    let mut w = chat(worker_rules()).await;
    let session = json!({"host":PLAYED_HOST,"account":"login","runtime":"codex"});
    let other = json!({"kind":"control","name":"other"});
    let value = json!({"seat":other,"asks":[],"topics":[],"turns":[],"sessions":[session]});
    let writer = w.h.p.connect(&w.h.p.identity("bridge"));
    writer.doc_create(DEPUTY, value.clone()).await.unwrap();
    let running = w.start().await;
    w.beats(2).await;
    assert!(w.adaptor.runs().is_empty());
    assert_eq!(w.h.doc(DEPUTY).await, value);

    let seat = json!({"kind":"control","name":"deputy"});
    w.amend(PLAYED_HOST, DEPUTY, |d| d["seat"] = seat.clone())
        .await;
    w.beats(1).await;
    w.until(DEPUTY, |d| d.get("sessions").is_none()).await;
    let forgotten = json!({"account":"login","binding":{"seat":seat,"number":1}});
    assert_eq!(w.adaptor.runs(), [forgotten]);
    running.stop().await.unwrap();
    w.check();
}

/// Without the section there is no seat, and taking it out ends the one there is.
#[tokio::test(start_paused = true)]
async fn rules_without_the_section_start_no_seat() {
    let mut w = chat(worker_rules()).await;
    let running = w.start().await;
    let desk = w.h.send("desk").await;
    w.h.ack(&desk).await;
    let written = |w: &W| w.h.p.hub.writes().iter().any(|x| x.name == DEPUTY);
    assert!(!written(&w));
    w.h.change(chat_rules()).await;
    w.seat_is("idle").await;
    w.h.change(worker_rules()).await;
    w.seat_is("off").await;
    w.until(DEPUTY, |d| d.get("serving").is_none()).await;
    running.stop().await.unwrap();
    w.check();
}
