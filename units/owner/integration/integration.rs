#![cfg(feature = "integration")]
//! The real program on a live JetStream hub, with the reads that its `unit.toml` gives it.
//! The bridge, the console, slack and the rules are played from the contracts' examples.
//! v2's `ask_answer_converse_and_refuse_forgery` (`crates/console/tests/owner_live.rs`),
//! without the console's own parts.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::Arc,
};

use chrono::Duration;
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Clock as _, Deliveries, Draft, Hub, HubError, Message, Reply, Revisions, Seat, State,
    UtcClock,
    hub::nats::NatsHub,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

const Q: &str = "q-0123abcd";

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The unit's program: in the pack's `bin/` where this test runs from its `tests/`.
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-owner")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-owner").into()
    }
}

fn layout() -> Layout {
    let hubs = CONTRACTS
        .iter()
        .filter(|(name, _)| name.ends_with("/hub.toml"))
        .map(|(name, text)| (name.clone(), text.clone()))
        .collect::<Vec<_>>();
    let own = include_str!("../unit.toml").to_owned();
    // The bridge as this test plays it: it reads its seats' notes.
    let bridge = "name = \"bridge\"\njob = \"Played.\"\nplatforms = []\nprovides = []\n\
                  consumes = [\"envelope.v1\"]\n";
    let units = [
        ("owner/unit.toml".to_owned(), own),
        ("bridge/unit.toml".to_owned(), bridge.to_owned()),
    ];
    let layout = Layout::from_files(&hubs).unwrap();
    layout.with_units(&units).unwrap()
}

/// The example `path` as its sender drafts it, under the id `id`.
fn example(path: &str, id: &str) -> Draft {
    let value: Value = serde_json::from_str(&CONTRACTS[path]).unwrap();
    let env = &value["env"];
    let mut draft = Draft::new(env["kind"].as_str().unwrap(), value["body"].clone()).id(id);
    if !env["about"].is_null() {
        draft = draft.about(serde_json::from_value(env["about"].clone()).unwrap());
    }
    if let (Some(seat), Some(role)) = (env["seat"].as_str(), env["role"].as_str()) {
        draft = draft.from_seat(seat, role);
    }
    draft
}

fn question(name: &str, id: &str) -> Draft {
    let path = format!("roles/evt.roles.question.v1.examples/ok/{name}.json");
    example(&path, id)
}

fn words(name: &str, id: &str) -> Draft {
    let path = format!("owner/req.owner.answer.v1.examples/ok/{name}.json");
    example(&path, id)
}

async fn ask(hub: &NatsHub, draft: Draft) -> Reply {
    let until = UtcClock.now() + Duration::minutes(5);
    let Answer::Reply(m) = hub.request(draft, until).await.unwrap() else {
        panic!("no answer")
    };
    Reply::of(&m.body).unwrap().1
}

fn thread_of(reply: &Reply) -> String {
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let value = reply.value.as_ref().unwrap();
    value["id"].as_str().unwrap().to_owned()
}

async fn until(writes: &mut Revisions, done: impl Fn(&Value) -> bool) -> Value {
    loop {
        let value = writes.next().await.unwrap().unwrap().value;
        if done(&value) {
            return value;
        }
    }
}

async fn note(inbox: &mut Deliveries) -> Message {
    let delivery = inbox.next().await.unwrap().unwrap();
    delivery.ack().await.unwrap();
    delivery.message.unwrap()
}

fn text(out: &Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout.clone()).unwrap()
}

/// The host file of a machine that runs the unit and the operator's commands.
fn host_file(live: &LaidOut, dir: &OwnedDir) -> PathBuf {
    let key = |who: &str| {
        let path = dir.path().join(who);
        fs::write(&path, live.credential(who).render()).unwrap();
        path
    };
    let settings = dir.path().join("host.toml");
    let host = format!(
        "[hub]\nurl = {hub:?}\ncredential = {operator:?}\n\
         [owner.hub]\nurl = {hub:?}\ncredential = {own:?}\n",
        hub = live.url(),
        operator = key("operator"),
        own = key("owner"),
    );
    fs::write(&settings, host).unwrap();
    settings
}

fn command(dir: &OwnedDir, settings: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(program());
    c.env("HGL_AI_HOST_FILE", settings).args(args);
    c.env("XDG_STATE_HOME", dir.path().join("state"));
    c
}

#[tokio::test]
async fn a_question_is_answered_once_and_its_seat_is_told() {
    let bridge_id = "bridge.host-a";
    let who = [
        "owner", bridge_id, "rules", "release", "console", "slack", "operator",
    ];
    let live = LaidOut::start(&layout(), &who).await;
    let dir = OwnedDir::new("owner").unwrap();
    let settings = host_file(&live, &dir);
    let command = |args: &[&str]| command(&dir, &settings, args);
    let connect = |who: &'static str| live.connect(who, Arc::new(UtcClock));
    let (bridge, console) = (connect(bridge_id).await, connect("console").await);
    let (bridge, console) = (bridge.unwrap(), console.unwrap());
    let (slack, operator) = (connect("slack").await, connect("operator").await);
    let (slack, operator) = (slack.unwrap(), operator.unwrap());
    let rules = json!({ "seat": [{ "name": "seat-ctl", "role": "controller" }] });
    let writer = connect("rules").await.unwrap();
    writer.doc_create("doc.rules.rules", rules).await.unwrap();
    let inbox = async |name: &str| {
        let seat = Seat::Control { name: name.into() };
        let opened = bridge.note_inbox(name, &seat).await;
        opened.unwrap().deliveries
    };
    let (mut seat, mut ctl) = (inbox("seat-a").await, inbox("seat-ctl").await);
    let daemon = Daemon(command(&["serve"]).spawn().unwrap());

    // The question becomes one thread.
    let name = format!("doc.owner.thread.{Q}");
    let mut record = operator.doc_watch(&name).await.unwrap();
    bridge.publish(question("ask", "ask-1")).await.unwrap();
    let t = until(&mut record, |t| t["state"] == "open").await;
    assert_eq!(t["title"], "Drain wording");
    assert_eq!(
        operator.doc_keys("doc.owner.thread.").await.unwrap(),
        [name.as_str()]
    );

    // A seat cannot give the owner's answer: the hub refuses its host both subjects.
    let forged = bridge.request(words("answer-console", "forged-1"), UtcClock.now());
    let forged = forged.await;
    assert!(matches!(forged, Err(HubError::Denied { .. })), "{forged:?}");
    let event = example(
        "owner/evt.owner.answer.v1.examples/ok/accept.json",
        "forged-2",
    );
    let forged = bridge.publish(event).await;
    assert!(matches!(forged, Err(HubError::Denied { .. })), "{forged:?}");

    // The answer is recorded once, and its seat has one note of it.
    let reply = ask(&console, words("answer-console", "answer-1")).await;
    assert_eq!(thread_of(&reply), Q);
    let first = note(&mut seat).await;
    assert_eq!(first.env.kind, "note.answer");
    assert_eq!(first.env.sender, "owner");
    assert_eq!(first.env.about.unwrap().ask.as_deref(), Some(Q));
    let said = first.body["text"].as_str().unwrap();
    assert!(
        said.starts_with("[owner] Answer from owner-a: q-0123abcd Drain wording (demo#12): accept")
            && said.contains("Use the card's (note: keep it simple)"),
        "{said}"
    );
    // The bridge says that a turn of the seat has the note, and the thread says so.
    let ended = json!({ "note": first.env.id, "kind": "note.answer", "sender": "owner",
        "seat": { "kind": "control", "name": "seat-a" }, "state": "ended", "end": "turn",
        "turn": "20261218T000000Z-host-a-1" });
    let ended = Draft::new("evt.bridge.note", ended).id("ended-1");
    bridge.publish(ended).await.unwrap();
    until(&mut record, |t| t["answer"]["taken_by"] == "seat-a").await;
    let late = ask(&console, words("answer-console", "answer-2")).await;
    assert_eq!(late.state, State::Refused);

    // After a restart nothing is sent again: the seat's next note is the next message's.
    drop(daemon);
    let _daemon = Daemon(command(&["serve"]).spawn().unwrap());
    let again = ask(&console, words("answer-console", "answer-1")).await;
    assert_ne!(again.state, State::Refused, "{again:?}");
    ask(&console, words("message", "message-1")).await;
    let next = note(&mut seat).await;
    assert_eq!(next.env.kind, "note.said");
    assert!(
        next.body["text"]
            .as_str()
            .unwrap()
            .contains("Keep the old name as an alias.")
    );

    // A conversation from slack goes to the controller of the rules, whose reply is in it.
    let c = thread_of(&ask(&slack, words("start-slack", "start-1")).await);
    let begun = note(&mut ctl).await;
    assert!(
        begun.body["text"]
            .as_str()
            .unwrap()
            .contains("Can we release weekly?")
    );
    let mut reply = question("message", "reply-1").from_seat("seat-ctl", "controller");
    reply.about = Some(hgl_ai_kit::About {
        ask: Some(c.clone()),
        ..Default::default()
    });
    let mut record = operator
        .doc_watch(&format!("doc.owner.thread.{c}"))
        .await
        .unwrap();
    bridge.publish(reply).await.unwrap();
    until(&mut record, |t| t["messages"][1]["sender"] == "seat-ctl").await;

    // A release's question: the operator's yes leaves it open, and the page's is taken.
    let path = "release/evt.release.question.v1.examples/ok/ask.json";
    let mut asked = example(path, "release-1");
    let r = "q-43460001";
    asked.about.as_mut().unwrap().ask = Some(r.into());
    let mut card = operator
        .doc_watch(&format!("doc.owner.thread.{r}"))
        .await
        .unwrap();
    let release = connect("release").await.unwrap();
    release.publish(asked).await.unwrap();
    until(&mut card, |t| t["state"] == "open").await;
    let relayed = ["thread", "answer", r, "option", "yes"];
    let refused = command(&relayed).output().unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let yes = json!({ "id": r, "type": "answer", "choice": "option", "option": "yes",
        "user": "github:o", "session": "ses-1" });
    let yes = Draft::new("req.owner.answer", yes).v(2).id("yes-1");
    assert_eq!(thread_of(&ask(&console, yes).await), r);
    until(&mut card, |t| t["answer"]["option"] == "yes").await;

    // The operator's commands.
    let list = text(&command(&["thread", "list"]).output().unwrap());
    assert!(list.contains(&c) && list.contains("q-0123abcd\tanswered\tquestion\tp2\tdemo#12"));
    let relay = [
        "thread",
        "say",
        c.as_str(),
        "--body",
        "Do so.",
        "--user",
        "owner",
    ];
    text(&command(&relay).output().unwrap());
    let relayed = note(&mut ctl).await;
    let said = relayed.body["text"].as_str().unwrap();
    assert!(
        said.contains("from owner, relayed by the operator"),
        "{said}"
    );

    // A decision by command, its correction, and a change of the rules from the thread.
    let decide = [
        "thread",
        "decide",
        &c,
        "--line",
        "Weekly.",
        "--message",
        "start-1",
    ];
    let done = text(&command(&decide).output().unwrap());
    let decision = done.split("decision ").nth(1).unwrap();
    let decision = decision.split(' ').next().unwrap();
    let t = until(&mut record, |t| t["decisions"][0]["id"] == decision).await;
    assert_eq!(t["messages"][0]["via"], "slack");
    let correct = ["thread", "correct", &c, decision, "--issue", "demo#7"];
    text(&command(&correct).output().unwrap());
    until(&mut record, |t| t["decisions"][0]["issue"] == "demo#7").await;
    let changed = json!({ "revision": 45, "keys": ["fleet.open_prs.demo"], "thread": c,
        "stamp": "20261218T182000Z", "reason": "demo may have 6" });
    let changed = Draft::new("evt.rules.changed", changed).id("rules-rev-45");
    writer.publish(changed).await.unwrap();
    until(&mut record, |t| t["changes"][0]["id"] == "rules-rev-45").await;

    // Words of the terminal: said while no hub is there, they go with the next ones.
    let said = dir.path().join("said.md");
    let away = dir.path().join("away.toml");
    let nowhere = fs::read_to_string(&settings).unwrap();
    fs::write(&away, nowhere.replace(live.url(), "nats://127.0.0.1:1")).unwrap();
    let say = |words: &str, of: &str, host: &std::path::Path| {
        fs::write(&said, words).unwrap();
        let args = [
            "thread",
            "record",
            "--day",
            "2026-12-23",
            "--of",
            of,
            "--body-file",
        ];
        let mut say = command(&args);
        say.arg(&said).env("HGL_AI_HOST_FILE", host);
        say.output().unwrap()
    };
    let kept = say("Land it, token=abc123.", "owner", &away);
    assert_eq!(kept.status.code(), Some(10), "{kept:?}");
    let mut lost = command(&["thread", "since"]);
    let lost = lost.env("HGL_AI_HOST_FILE", &away).output().unwrap();
    assert_eq!((lost.status.code(), lost.stdout.len()), (Some(10), 0));
    let why = String::from_utf8_lossy(&lost.stderr);
    assert!(why.lines().last().unwrap().starts_with("owner: "), "{why}");
    let health = text(&command(&["thread", "health"]).output().unwrap());
    assert!(health.contains("not recorded yet: 1,"), "{health}");
    let done = text(&say("Both builds passed.", "operator", &settings));
    let day = text(&command(&["thread", "show", &done[..10]]).output().unwrap());
    let in_day = [
        day.find("Land it, [redacted]"),
        day.find("Both builds passed."),
    ];
    assert!(in_day[0].is_some() && in_day[0] < in_day[1], "{day}");
    assert!(day.contains("The terminal, 23 December 2026"), "{day}");

    // What is old, from a file, twice: no seat hears of it.
    let old = dir.path().join("old.jsonl");
    let rows = ["thread", "decision-of-a-thread", "decision-of-a-day"].map(|name| {
        let path = format!("owner/req.owner.import.v1.examples/ok/{name}.json");
        let value: Value = serde_json::from_str(&CONTRACTS[&path]).unwrap();
        value["body"].to_string() + "\n"
    });
    fs::write(&old, rows.concat()).unwrap();
    let import = || {
        let mut import = command(&["thread", "import"]);
        import.arg(&old);
        import
    };
    let dry = text(&import().arg("--dry-run").output().unwrap());
    assert!(dry.contains("threads: 1 would come in, 0 were"), "{dry}");
    let first = text(&import().output().unwrap());
    assert!(first.contains("decisions: 2 came in, 0 were"), "{first}");
    let again = text(&import().output().unwrap());
    assert!(again.contains("decisions: 0 came in, 2 were"), "{again}");
    let found = ["thread", "find", "--decided", "old log format"];
    let found = text(&command(&found).output().unwrap());
    assert!(found.contains("q-39480001") && found.contains("dec-3948-0001"));

    let show = text(&command(&["thread", "show", &c]).output().unwrap());
    assert!(show.contains(&format!("{decision}, ")) && show.contains("(demo#7): Weekly."));
    assert!(show.contains("The card's wording is on page 3.") && show.contains("Do so."));
    let close = ["thread", "override", "close", &c, "--reason", "a test"];
    text(&command(&close).output().unwrap());
    let refused = command(&["thread", "close", &c]).output().unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");

    // Closing an open question without an answer sends its seat note.answer with `closed` true.
    let closed_q = "q-47310001";
    let mut asked_close = question("ask", "ask-close");
    asked_close.about.as_mut().unwrap().ask = Some(closed_q.into());
    let mut closed_rec = operator
        .doc_watch(&format!("doc.owner.thread.{closed_q}"))
        .await
        .unwrap();
    bridge.publish(asked_close).await.unwrap();
    until(&mut closed_rec, |t| t["state"] == "open").await;
    let close_q = [
        "thread",
        "override",
        "close",
        closed_q,
        "--reason",
        "asked again as q-47310002.",
    ];
    text(&command(&close_q).output().unwrap());
    let closed_note = note(&mut seat).await;
    assert_eq!(closed_note.env.kind, "note.answer");
    assert_eq!(closed_note.env.sender, "owner");
    let closed_about = closed_note.env.about.unwrap();
    assert_eq!(closed_about.ask.as_deref(), Some(closed_q));
    assert_eq!(closed_note.body["closed"], true);
    assert!(closed_note.body["by"].is_null());
    assert_eq!(
        closed_note.body["text"],
        "[operator] Question q-47310001 was closed with no answer: asked again as q-47310002.\n"
    );
    let health = text(&command(&["thread", "health"]).output().unwrap());
    assert!(health.contains("settings"), "{health}");
    let health = ask(&operator, Draft::new("req.owner.health", json!({}))).await;
    let checks = &health.value.unwrap()["checks"];
    let checks = checks.as_array().unwrap().iter();
    let bad: Vec<_> = checks.filter(|c| c["level"] != "ok").collect();
    assert!(bad.is_empty(), "{bad:?}");
}

/// With the reads and the rights of the real layout: the deputy's proposal becomes a write of
/// the forge once the owner has tapped it, and its reply a change of the thread. A reply that
/// leaves the outcome open brings the same write again, which this hub lets through.
#[tokio::test]
async fn a_proposal_is_tapped_and_done() {
    let bridge_id = "bridge.host-a";
    let who = ["owner", bridge_id, "rules", "console", "forge", "operator"];
    let live = LaidOut::start(&layout(), &who).await;
    let dir = OwnedDir::new("owner-gate").unwrap();
    let settings = host_file(&live, &dir);
    let host = fs::read_to_string(&settings).unwrap();
    let host = host + "[owner.tuning]\nact_wait_seconds = 5\n";
    fs::write(&settings, host).unwrap();
    let connect = async |who: &str| live.connect(who, Arc::new(UtcClock)).await.unwrap();
    let (bridge, console) = (connect(bridge_id).await, connect("console").await);
    let (forge, operator) = (connect("forge").await, connect("operator").await);
    let rules = json!({
        "deputy": { "host": "host-a", "default": "quick",
            "models": { "quick": { "model": "model-a", "accounts": ["claude-a"] } } },
        "powers": { "task": { "asked": "tap", "alone": "tap" } },
    });
    let writer = connect("rules").await;
    writer.doc_create("doc.rules.rules", rules).await.unwrap();
    let mut asked = forge.requests("forge").await.unwrap();
    let _daemon = Daemon(command(&dir, &settings, &["serve"]).spawn().unwrap());

    let c = thread_of(&ask(&console, words("start-slack", "start-1")).await);
    let name = format!("doc.owner.thread.{c}");
    let mut record = operator.doc_watch(&name).await.unwrap();
    let path = "roles/evt.roles.proposed.v1.examples/ok/task.json";
    let mut proposed = example(path, "proposed-1");
    proposed.about = Some(hgl_ai_kit::About {
        ask: Some(c.clone()),
        ..Default::default()
    });
    bridge.publish(proposed).await.unwrap();
    until(&mut record, |t| t["proposals"][0]["state"] == "waiting").await;
    let tap = json!({ "type": "accept", "id": c, "proposal": "prop-3964-task",
        "session": "ses-1", "user": "github:owner-login" });
    let tap = Draft::new("req.owner.answer", tap).v(2).id("tap-1");
    assert_eq!(ask(&console, tap).await.state, State::Done);

    let write = asked.next().await.unwrap().unwrap();
    let m = write.message.clone().unwrap();
    assert_eq!((m.env.sender.as_str(), m.env.v), ("owner", 2));
    let open = "not confirmed in time: the forge could not be reached. Ask again under the \
                same key: it is not made twice";
    let open = Reply::refused(open).body(&m.env.id);
    forge.answer(&m, open).await.unwrap();
    write.ack().await.unwrap();
    let first = m;
    let write = asked.next().await.unwrap().unwrap();
    let m = write.message.clone().unwrap();
    assert_ne!(m.env.id, first.env.id);
    assert_eq!(m.body, first.body);
    let filed = json!({ "op": "create_issue", "key": m.body["key"], "number": 40,
        "created": true });
    let filed = Reply::value(filed).body(&m.env.id);
    forge.answer(&m, filed).await.unwrap();
    write.ack().await.unwrap();
    let t = until(&mut record, |t| t["proposals"][0]["state"] == "done").await;
    assert_eq!(
        (&t["changes"][0]["issue"], &t["changes"][0]["by"]),
        (&json!(40), &json!("tap"))
    );
}

/// As many threads as v2 has, and more text: found by the real program, right after a write
/// too, with the lines of a day. The time of a search is printed, and nothing is asserted
/// of it.
#[tokio::test]
async fn a_search_of_300_threads() {
    let live = LaidOut::start(&layout(), &["owner", "state", "console", "operator"]).await;
    let dir = OwnedDir::new("owner-find").unwrap();
    let settings = host_file(&live, &dir);
    let command = |args: &[&str]| command(&dir, &settings, args);
    let connect = async |who| live.connect(who, Arc::new(UtcClock)).await.unwrap();
    let (owner, state) = (connect("owner").await, connect("state").await);
    let (console, operator) = (connect("console").await, connect("operator").await);
    let mut bytes = 0;
    for n in 0..300 {
        let at = format!("20261201T{:02}{:02}00Z", n / 60, n % 60);
        let text = format!("Déjà said of thread {n}: the landing waits. ").repeat(20);
        let said = |m| {
            json!({ "id": format!("m-{n}-{m}"), "sender": "owner", "at": at,
            "body": text })
        };
        let thread = json!({ "id": format!("c-{n:08x}"), "kind": "conversation",
            "title": format!("Thread {n}"), "state": "open", "seat": "seat-ctl",
            "created_at": at, "updated_at": at, "seq": 0,
            "messages": (0..10).map(said).collect::<Vec<_>>() });
        bytes += thread.to_string().len();
        let name = format!("doc.owner.thread.c-{n:08x}");
        owner.doc_create(&name, thread).await.unwrap();
    }
    let opened = json!({ "by": "m-7-0", "seat": { "kind": "control", "name": "seat-ctl" } });
    let name = "doc.owner.opened.c-00000007";
    owner.doc_create(name, opened).await.unwrap();
    let line = json!({ "at": "20261222T090000Z", "kind": "release", "text": "demo v1.4.0",
        "repo": "demo", "version": "v1.4.0" });
    let day = json!({ "day": "2026-12-22", "folded": { "place": 1, "id": "evt-1" },
        "lines": [line] });
    state
        .doc_create("doc.state.day.2026-12-22", day)
        .await
        .unwrap();
    let _daemon = Daemon(command(&["serve"]).spawn().unwrap());

    let find = async |body: Value| {
        let reply = ask(&console, Draft::new("req.owner.find", body)).await;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        reply.value.unwrap()
    };
    // Every thread has these words, one alone has the number, and no thread the last.
    let all = find(json!({ "words": "landing deja \"the landing\"" })).await;
    assert_eq!(all["threads"].as_array().unwrap().len(), 50);
    let one = find(json!({ "words": "\"thread 299:\" waits" })).await;
    assert_eq!(one["threads"][0]["id"], "c-0000012b");
    assert!(one["next"].is_null());
    find(json!({ "words": "nowhere landing" })).await;
    let health = async || {
        let health = ask(&operator, Draft::new("req.owner.health", json!({}))).await;
        let checks = health.value.unwrap()["checks"].clone();
        let check = |name: &str| {
            let mut all = checks.as_array().unwrap().iter();
            all.find(|c| c["name"] == name).unwrap()["detail"].to_string()
        };
        (check("search"), check("texts"))
    };
    let (search, texts) = health().await;
    println!("{} KiB: {search}, {texts}", bytes >> 10);
    assert!(
        texts.contains("300 threads and 1 lines of 1 days"),
        "{texts}"
    );

    let said = json!({ "id": "c-00000007", "type": "owner_message", "user": "github:o",
        "body": "A zoned_datetime." });
    ask(&console, Draft::new("req.owner.answer", said).id("said-1")).await;
    let found = text(&command(&["thread", "find", "zone"]).output().unwrap());
    assert!(found.contains("said-1: A [zone]d_datetime."), "{found}");
    println!("after a write: {}", health().await.0);
    let at = [
        "thread",
        "show",
        "c-00000007",
        "--at",
        "said-1",
        "--before",
        "1",
    ];
    let at = text(&command(&at).output().unwrap());
    assert!(
        at.starts_with("(9 older: ") && at.contains("[m-7-9] "),
        "{at}"
    );
    // Those of the last of its five hours, and the one that was written to.
    let since = command(&["thread", "since", "20261201T040000Z", "--json"]).output();
    let since: Value = serde_json::from_str(&text(&since.unwrap())).unwrap();
    assert_eq!(since["lines"].as_array().unwrap().len(), 20, "{since}");
    assert!(since["more"].as_u64().unwrap() >= 40, "{since}");
    // The next one, as the mod asks for it: by standard input.
    let mut next = command(&["thread", "since", "--after-file", "-", "--json"]);
    let next = next.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut next = next.spawn().unwrap();
    let given = since["next"].to_string();
    let mut stdin = next.stdin.take().unwrap();
    stdin.write_all(given.as_bytes()).unwrap();
    drop(stdin);
    let next: Value = serde_json::from_str(&text(&next.wait_with_output().unwrap())).unwrap();
    assert_eq!(next["lines"], json!([]));
    let released = command(&["thread", "find", "v1.4.0", "--json"]).output();
    let released: Value = serde_json::from_str(&text(&released.unwrap())).unwrap();
    assert_eq!(released["days"][0]["day"], "2026-12-22");
}

/// The mod of the operator's session (`terminal/`) in a played session, in node.
#[test]
fn the_terminals_mod() {
    let dir = OwnedDir::new("owner-terminal").unwrap();
    let (module, script) = (dir.path().join("register.mjs"), dir.path().join("test.mjs"));
    fs::write(&module, include_str!("../terminal/hooks/register.js")).unwrap();
    fs::write(&script, include_str!("../tests/terminal.mjs")).unwrap();
    let run = Command::new("node").arg(script).arg(module).output();
    let run = run.expect("node");
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{text}");
}
