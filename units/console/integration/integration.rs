#![cfg(feature = "integration")]
//! The real program on a live JetStream hub, with the reads that its `unit.toml` gives it.
//! The contracts' examples play the other units.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

use hgl_ai_kit::{
    Hub, UtcClock,
    hub::Draft,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Map, Value, json};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;
#[path = "live/answer.rs"]
mod answer;
#[path = "live/signin.rs"]
mod signin;

const GUARD: Duration = Duration::from_secs(60);
/// A hang guard too: so many beats, one each second, in one wait for a change.
const MOST_BEATS: u32 = 120;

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
        dir.with_file_name("bin").join("hgl-ai-console")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-console").into()
    }
}

fn layout() -> Layout {
    let hubs = CONTRACTS
        .iter()
        .filter(|(name, _)| name.ends_with("/hub.toml"))
        .map(|(name, text)| (name.clone(), text.clone()))
        .collect::<Vec<_>>();
    let unit = (
        "console/unit.toml".to_owned(),
        include_str!("../unit.toml").to_owned(),
    );
    let layout = Layout::from_files(&hubs).unwrap();
    layout.with_units(&[unit]).unwrap()
}

/// The good examples of a contract, by their file's name.
fn examples(contract: &str) -> impl Iterator<Item = (String, Value)> {
    // `alive.v1` is of no unit.
    let unit = match contract.split('.').collect::<Vec<_>>()[..] {
        [_, _] => "common",
        ref id => id[1],
    };
    let dir = format!("{unit}/{contract}.examples/ok/");
    CONTRACTS.iter().filter_map(move |(name, text)| {
        let file = name.strip_prefix(&dir)?.strip_suffix(".json")?;
        Some((file.to_owned(), serde_json::from_str(text).unwrap()))
    })
}

/// `value` without who gave an answer or tapped, wherever that stands.
fn without_who(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|name, _| name != "user" && name != "handle");
            fields.values_mut().for_each(without_who);
        }
        Value::Array(all) => all.iter_mut().for_each(without_who),
        _ => {}
    }
}

fn ask(address: &str, path: &str, host: &str) -> (u16, BufReader<TcpStream>) {
    let mut stream = TcpStream::connect(address).unwrap();
    // A hang guard: the page has a beat each second.
    stream.set_read_timeout(Some(GUARD)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let mut status = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some(rest) = line.strip_prefix("HTTP/1.1 ") {
            status = rest[..3].parse().unwrap();
        }
        if line.trim_end().is_empty() {
            return (status, reader);
        }
    }
}

fn body(address: &str, path: &str) -> (u16, String) {
    let (status, mut reader) = ask(address, path, address);
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    (status, text)
}

/// The page's data, kept as the page keeps it, over one connection.
struct Page {
    lines: BufReader<TcpStream>,
    docs: Map<String, Value>,
    status: Value,
}

impl Page {
    fn open(address: &str) -> Self {
        let (status, lines) = ask(address, "/api/live/v2", address);
        assert_eq!(status, 200);
        Self {
            lines,
            docs: Map::new(),
            status: Value::Null,
        }
    }

    /// Take updates until `done`. Each is waited for, and a beat comes in between.
    fn until(&mut self, done: impl Fn(&Self) -> bool) {
        let mut beats = 0;
        while !done(self) {
            assert!(beats < MOST_BEATS, "it does not come: {}", self.status);
            let mut line = String::new();
            assert!(self.lines.read_line(&mut line).unwrap() > 0, "it ended");
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let mut update: Value = serde_json::from_str(data).unwrap();
            if update["status"].is_object() {
                self.status = update["status"].take();
            }
            if let Value::Object(docs) = update["docs"].take() {
                self.docs.extend(docs);
                self.docs.retain(|_, doc| !doc.is_null());
            } else {
                beats += 1;
            }
        }
    }
}

/// The identity of `unit`, that of `host` where its row gives each host one.
fn identity(layout: &Layout, unit: &str, host: &str) -> String {
    match layout.units.iter().any(|u| u.unit == unit && u.per_host) {
        true => format!("{unit}.{host}"),
        false => unit.to_owned(),
    }
}

#[tokio::test]
async fn the_page_shows_the_documents_of_a_real_hub_and_follows_them() {
    let layout = layout();
    let own = |unit: &str| identity(&layout, unit, "host-a");
    let (builder, tester, bridge) = (own("builder"), own("tester"), own("bridge"));
    let coord_id = own("coordinator");
    let units = [
        "console", "state", "rules", &builder, &tester, "deploy", "usage", "owner", &bridge,
        &coord_id, "notifier",
    ];
    let live = LaidOut::start(&layout, &units).await;
    let connect = |who: &'static str| live.connect(who, Arc::new(UtcClock));
    let state = connect("state").await.unwrap();
    let rules = connect("rules").await.unwrap();
    let mut tasks = Map::new();
    for (file, task) in examples("doc.state.task.v1") {
        let name = format!("doc.state.task.demo.{file}");
        state.doc_create(&name, task.clone()).await.unwrap();
        tasks.insert(name, task);
    }
    assert!(tasks.len() > 20);
    let (_, fleet) = examples("doc.rules.v2")
        .find(|(n, _)| n == "fleet")
        .unwrap();
    rules
        .doc_create("doc.rules.rules", fleet.clone())
        .await
        .unwrap();
    let (_, timeline) = examples("doc.state.timeline.v1")
        .find(|(n, _)| n == "assigned-and-coding")
        .unwrap();
    // Its turn's event, which the page's count reads at its place.
    let mut timeline = timeline;
    let (_, mut turn) = examples("evt.bridge.turn.v3")
        .find(|(n, _)| n == "failed")
        .unwrap();
    turn["body"]["ending"] = json!({ "kind": "limit", "limit": "time" });
    let event = Draft::new("evt.bridge.turn", turn["body"].take()).v(3);
    let hub = live.connect(&bridge, Arc::new(UtcClock)).await.unwrap();
    let sent = hub.publish(event).await.unwrap();
    let rows = timeline["rows"].as_array_mut().unwrap();
    let row = (rows.iter_mut())
        .find(|r| r["kind"] == "evt.bridge.turn")
        .unwrap();
    row["id"] = json!(sent.id);
    row["place"] = json!(sent.place.seq);
    let name = "doc.state.timeline.demo.v3-building";
    state.doc_create(name, timeline.clone()).await.unwrap();

    // What health, accounts and machine activity read.
    let mut others = Map::new();
    for (of, contract) in [
        ("doc.state.host", "doc.state.host.v1"),
        ("doc.state.thread", "doc.state.thread.v2"),
        ("doc.state.seat.control", "doc.state.seat.v2"),
        ("doc.state.usual", "doc.state.usual.v1"),
        ("doc.deploy.host", "doc.deploy.host.v1"),
        ("doc.rules.alive", "alive.v1"),
        ("doc.bridge.alive", "alive.v1"),
        ("doc.builder.build", "doc.builder.build.v2"),
        ("doc.tester.run", "doc.tester.run.v2"),
        ("doc.usage.account", "doc.usage.account.v1"),
        ("doc.usage.host", "doc.usage.host.v1"),
        ("doc.usage.seat.control", "doc.usage.seat.v1"),
        ("doc.bridge.load", "doc.bridge.load.v1"),
        ("doc.owner.thread", "doc.owner.thread.v1"),
        ("doc.coordinator.wait", "wait.v1"),
    ] {
        let unit = own(of.split('.').nth(1).unwrap());
        let hub = live.connect(&unit, Arc::new(UtcClock)).await.unwrap();
        let before = others.len();
        for (file, mut doc) in examples(contract) {
            let name = format!("{of}.{file}");
            hub.doc_create(&name, doc.clone()).await.unwrap();
            // Of a question's thread the page is not given who answered.
            if contract == "doc.owner.thread.v1" {
                without_who(&mut doc);
                for message in doc
                    .get_mut("messages")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    message.as_object_mut().unwrap().remove("body");
                }
            }
            // Of a thread only the title is shown.
            if contract == "doc.state.thread.v2" {
                if let Some(title) = doc["issue_text"].get("title") {
                    others.insert(name, json!({ "issue_text": { "title": title } }));
                }
                continue;
            }
            // Of a seat only the turns by day.
            if contract == "doc.usage.seat.v1" && doc.get("days").is_none() {
                continue;
            }
            let status = doc["status"].as_str();
            let activity = matches!(contract, "doc.builder.build.v2" | "doc.tester.run.v2");
            if activity || status.is_none_or(|s| ["queued", "paused", "running"].contains(&s)) {
                others.insert(name, doc);
            }
        }
        assert!(others.len() > before, "{of}");
    }
    for prefix in ["doc.builder.build.", "doc.tester.run."] {
        let mut by_host: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (name, doc) in &others {
            if !name.starts_with(prefix)
                || doc["status"]
                    .as_str()
                    .is_some_and(|s| ["queued", "paused", "running"].contains(&s))
            {
                continue;
            }
            by_host
                .entry(doc["host"].as_str().unwrap().into())
                .or_default()
                .push((doc["ended_at"].as_str().unwrap_or("").into(), name.clone()));
        }
        for rows in by_host.values_mut() {
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            for (_, name) in rows.iter().skip(5) {
                others.remove(name);
            }
        }
    }
    // Three that are one document each, which is its own name.
    let (_, acts) = examples("doc.owner.acts.v1")
        .find(|(n, _)| n == "two-acts")
        .unwrap();
    let owner = connect("owner").await.unwrap();
    let name = "doc.owner.acts";
    owner.doc_create(name, acts.clone()).await.unwrap();
    others.insert(name.into(), acts);
    let (_, counts) = examples("doc.notifier.wakes.v1")
        .find(|(n, _)| n == "rows-by-day")
        .unwrap();
    let notifier = connect("notifier").await.unwrap();
    let name = "doc.notifier.wakes";
    notifier.doc_create(name, counts.clone()).await.unwrap();
    others.insert(name.into(), counts);
    let (_, accounts) = examples("doc.coordinator.accounts.v1")
        .find(|(n, _)| n == "every-other-cause")
        .unwrap();
    let coordinator = connect("coordinator").await.unwrap();
    let name = "doc.coordinator.accounts";
    coordinator
        .doc_create(name, accounts.clone())
        .await
        .unwrap();
    others.insert(name.into(), accounts);

    let dir = OwnedDir::new("console").unwrap();
    let key = dir.path().join("console.nk");
    fs::write(&key, live.credential("console").render()).unwrap();
    let settings = dir.path().join("host.toml");
    let write = |hours: u32| {
        let text = format!(
            "[console]\nport = 0\n[console.hub]\nurl = {:?}\ncredential = {key:?}\n\
             [console.tuning]\nlanded_hours = {hours}\nhub_check_seconds = 1\nbeat_seconds = 1\n",
            live.url()
        );
        fs::write(&settings, text).unwrap();
    };
    write(720);
    let mut daemon = Daemon(
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &settings)
            .args(["serve"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut said = String::new();
    let mut stdout = BufReader::new(daemon.0.stdout.take().unwrap());
    stdout.read_line(&mut said).unwrap();
    let address = (said.trim_end())
        .strip_prefix("the page is at http://")
        .and_then(|rest| rest.strip_suffix('/'))
        .expect(&said)
        .to_owned();

    // The page's data are the documents, and that the console itself runs.
    let mut page = Page::open(&address);
    let sign = |p: &Page| {
        let mut names = p.docs.keys();
        names.find(|n| n.starts_with("doc.console.alive.")).cloned()
    };
    page.until(|p| {
        let sources = p.status["sources"].as_object();
        sign(p).is_some() && sources.is_some_and(|s| s.values().all(Value::is_null))
    });
    let runs = page.docs.remove(&sign(&page).unwrap()).unwrap();
    assert_eq!(runs["unit"], "console");
    let shown_rules = json!({
        "queue_priority": fleet["queue_priority"],
        "freezes": fleet["freezes"],
        "schedules": fleet["schedules"],
        "screen_rules": fleet["screen_rules"],
        "stall_limits": fleet["stall_limits"],
        "fleet": {
            "status_post_every": fleet["fleet"]["status_post_every"],
            "nightly_repos": fleet["fleet"]["nightly_repos"],
            "open_prs": fleet["fleet"]["open_prs"],
            "idle_intake_minutes": fleet["fleet"]["idle_intake_minutes"],
            "priority_idle_minutes": fleet["fleet"]["priority_idle_minutes"],
        },
    });
    assert_eq!(page.docs.remove("doc.rules.rules"), Some(shown_rules));
    let (shown, rest): (Map<_, _>, Map<_, _>) =
        (page.docs.clone().into_iter()).partition(|(name, _)| name.starts_with("doc.state.task."));
    assert_eq!(shown, tasks);
    // Of these the page is given some fields, each as it is in the document.
    assert!(rest.keys().eq(others.keys()), "{:?}", rest.keys());
    for (name, doc) in &rest {
        let doc = doc.as_object().unwrap();
        assert!(!doc.is_empty(), "{name}");
        for (field, value) in doc {
            assert_eq!(value, &others[name][field], "{name} {field}");
        }
    }
    assert_eq!(page.status["refused"], json!([]));

    // A change, a new task and a deletion come over the same connection.
    let building = "doc.state.task.demo.v3-building";
    let doc = state.doc_get(building).await.unwrap().unwrap();
    let mut changed = doc.value.clone();
    changed["round"] = json!(7);
    state
        .doc_update(building, changed.clone(), doc.revision)
        .await
        .unwrap();
    page.until(|p| p.docs[building] == changed);
    let new = "doc.state.task.demo.2500";
    let at = state.doc_create(new, changed).await.unwrap();
    page.until(|p| p.docs.contains_key(new));
    state.doc_delete(new, at).await.unwrap();
    page.until(|p| !p.docs.contains_key(new));

    // A setting is taken without a restart, and the page has the value in force.
    write(48);
    page.until(|p| p.status["landed_hours"] == 48);

    let (status, text) = body(&address, "/api/timeline/demo.v3-building");
    let rows: Value = serde_json::from_str(&text).unwrap();
    assert_eq!((status, &rows["rows"]), (200, &timeline["rows"]));
    assert_eq!(rows["no_reviews"], Value::Null);
    let (status, text) = body(&address, "/api/turns/demo.v3-building");
    let turns: Value = serde_json::from_str(&text).unwrap();
    let one = json!({ "ended": 1, "limited": 1, "unread": 0 });
    assert_eq!((status, turns), (200, one));
    assert_eq!(body(&address, "/api/turns/demo.none").0, 404);
    assert_eq!(body(&address, "/api/timeline/demo.none").0, 404);
    for (path, holds) in [
        ("/", "app.js"),
        ("/app.js", "model.js"),
        ("/model.js", "export function tasks"),
        ("/chat.js", "export function chatting"),
        ("/drafts.js", "export function desk"),
        ("/find.js", "export function parse"),
        ("/smooth.js", "export function change"),
        ("/tap.js", "export function tapping"),
        ("/proof.js", "export async function prove"),
    ] {
        let (status, text) = body(&address, path);
        assert!(status == 200 && text.contains(holds), "{path}");
    }
    assert_eq!(ask(&address, "/", "other.example").0, 421);

    // It says so when it has lost the hub, and keeps what it knew.
    let known = page.docs.clone();
    drop(live);
    page.until(|p| p.status["lost"].is_string());
    assert_eq!(page.docs, known);
}

/// The words and the order of the page, in node, on the files as they are embedded.
#[test]
fn the_pages_own_tests() {
    let dir = OwnedDir::new("console-web").unwrap();
    for (name, text) in [
        ("live.js", include_str!("../web/live.js")),
        ("live.test.mjs", include_str!("../tests/live.test.mjs")),
        ("chat.js", include_str!("../web/chat.js")),
        ("chat.test.mjs", include_str!("../tests/chat.test.mjs")),
        ("drafts.js", include_str!("../web/drafts.js")),
        ("drafts.test.mjs", include_str!("../tests/drafts.test.mjs")),
        ("find.js", include_str!("../web/find.js")),
        ("find.test.mjs", include_str!("../tests/find.test.mjs")),
        ("model.js", include_str!("../web/model.js")),
        ("model.test.mjs", include_str!("../tests/model.test.mjs")),
        ("tap.js", include_str!("../web/tap.js")),
        ("tap.test.mjs", include_str!("../tests/tap.test.mjs")),
        ("package.json", r#"{ "type": "module" }"#),
    ] {
        fs::write(dir.path().join(name), text).unwrap();
    }
    let run = Command::new("node")
        .args([
            "--test",
            "live.test.mjs",
            "chat.test.mjs",
            "drafts.test.mjs",
            "find.test.mjs",
            "model.test.mjs",
            "tap.test.mjs",
        ])
        .current_dir(dir.path())
        .output()
        .expect("node");
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{text}");
}

/// A browser that ends or hangs is reported with the step where it did, and node ends.
#[test]
fn a_browser_that_stops_is_reported() {
    let dir = OwnedDir::new("console-browser").unwrap();
    for (name, text) in [
        ("browser.mjs", include_str!("../tests/browser.mjs")),
        (
            "browser.test.mjs",
            include_str!("../tests/browser.test.mjs"),
        ),
        ("package.json", r#"{ "type": "module" }"#),
    ] {
        fs::write(dir.path().join(name), text).unwrap();
    }
    let run = Command::new("node")
        .args(["--test", "browser.test.mjs"])
        .current_dir(dir.path())
        .output()
        .expect("node");
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{text}");
}

/// How the page changes, the chat, and the list of threads, in a real browser with the page's files as they are embedded. A
/// host without one, or whose sandbox does not let it start, runs the rest and says so: a
/// need of the step in `tests.toml` would leave the whole verdict open there.
#[test]
fn a_change_moves_the_page_smoothly() {
    let dir = OwnedDir::new("console-smooth").unwrap();
    fs::create_dir(dir.path().join("web")).unwrap();
    for (name, text) in [
        ("web/index.html", include_str!("../web/index.html")),
        ("web/app.css", include_str!("../web/app.css")),
        ("web/signin.css", include_str!("../web/signin.css")),
        ("web/app.js", include_str!("../web/app.js")),
        ("web/live.js", include_str!("../web/live.js")),
        ("web/chat.js", include_str!("../web/chat.js")),
        ("web/drafts.js", include_str!("../web/drafts.js")),
        ("web/find.js", include_str!("../web/find.js")),
        ("web/key.js", include_str!("../web/key.js")),
        ("web/model.js", include_str!("../web/model.js")),
        ("web/proof.js", include_str!("../web/proof.js")),
        ("web/session.js", include_str!("../web/session.js")),
        ("web/smooth.js", include_str!("../web/smooth.js")),
        ("web/tap.js", include_str!("../web/tap.js")),
        ("browser.mjs", include_str!("../tests/browser.mjs")),
        ("burst.mjs", include_str!("../tests/burst.mjs")),
        ("smooth.test.mjs", include_str!("../tests/smooth.test.mjs")),
        ("talk.test.mjs", include_str!("../tests/talk.test.mjs")),
        ("threads.mjs", include_str!("../tests/threads.mjs")),
        (
            "threads.test.mjs",
            include_str!("../tests/threads.test.mjs"),
        ),
        ("package.json", r#"{ "type": "module" }"#),
    ] {
        fs::write(dir.path().join(name), text).unwrap();
    }
    let run = Command::new("node")
        .args([
            "--test",
            "smooth.test.mjs",
            "talk.test.mjs",
            "threads.test.mjs",
        ])
        .current_dir(dir.path())
        .output()
        .expect("node");
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{text}");
    if text.contains("# SKIP") {
        eprintln!("not run: no Chrome on PATH that may be started, and no HGL_AI_TEST_BROWSER");
    }
}
