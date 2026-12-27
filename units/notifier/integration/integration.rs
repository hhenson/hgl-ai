#![cfg(feature = "integration")]
//! The real program on a live JetStream hub, with the reads that its `unit.toml` gives it.
//! Other units play contract examples, and a listener here plays the channel.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command},
    sync::{Arc, mpsc},
};

use futures::StreamExt;
use hgl_ai_kit::{
    Draft, Hub, Revisions, UtcClock,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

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
        dir.with_file_name("bin").join("hgl-ai-notifier")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-notifier").into()
    }
}

fn layout() -> Layout {
    let hubs = CONTRACTS
        .iter()
        .filter(|(name, _)| name.ends_with("/hub.toml"))
        .map(|(name, text)| (name.clone(), text.clone()))
        .collect::<Vec<_>>();
    let unit = (
        "notifier/unit.toml".to_owned(),
        include_str!("../unit.toml").to_owned(),
    );
    let layout = Layout::from_files(&hubs).unwrap();
    layout.with_units(&[unit]).unwrap()
}

/// An ntfy server: it answers with each status in turn, the last one from then on, and
/// gives the test each request's title header and body.
fn channel(statuses: &'static [u16]) -> (String, mpsc::Receiver<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/topic", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut left = statuses;
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut title, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let Some((name, value)) = line.trim_end().split_once(": ") else {
                    if line.trim_end().is_empty() {
                        break;
                    }
                    continue;
                };
                match name.to_ascii_lowercase().as_str() {
                    "title" => title = value.to_owned(),
                    "content-length" => length = value.parse().unwrap(),
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let status = left[0];
            left = if left.len() > 1 { &left[1..] } else { left };
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if tx.send((title, String::from_utf8(body).unwrap())).is_err() {
                return;
            }
        }
    });
    (url, rx)
}

async fn until(writes: &mut Revisions, state: &str) -> Value {
    loop {
        let value = writes.next().await.unwrap().unwrap().value;
        if value["state"] == state {
            return value;
        }
    }
}

#[tokio::test]
async fn an_escalation_reaches_the_owner_through_the_real_program() {
    let who = ["notifier", "coordinator", "rules", "operator"];
    let live = LaidOut::start(&layout(), &who).await;
    let dir = OwnedDir::new("notifier").unwrap();
    let key = |who: &str| {
        let path = dir.path().join(who);
        fs::write(&path, live.credential(who).render()).unwrap();
        path
    };
    let (url, requests) = channel(&[500, 200]);
    let settings = dir.path().join("host.toml");
    fs::write(
        &settings,
        format!(
            "[hub]\nurl = {hub:?}\ncredential = {operator:?}\n\
             [notifier]\nissue_url = \"https://forge.example/o/{{repo}}/issues/{{n}}\"\n\
             [notifier.hub]\nurl = {hub:?}\ncredential = {own:?}\n\
             [notifier.tuning]\nretry_min_seconds = 1\n\
             [[notifier.notify]]\nkind = \"ntfy\"\nurl = {url:?}\n",
            hub = live.url(),
            operator = key("operator"),
            own = key("notifier"),
        ),
    )
    .unwrap();
    let command = |args: &[&str]| {
        let mut c = Command::new(program());
        c.env("HGL_AI_HOST_FILE", &settings).args(args);
        c
    };
    let connect = |who: &'static str| live.connect(who, Arc::new(UtcClock));
    let rules = connect("rules").await.unwrap();
    let row = json!({ "event": "evt.coordinator.decision",
        "when": { "action": ["escalate"], "state": ["applied"] } });
    let mut wakes = row.clone();
    wakes["stage"] = json!("beside");
    wakes["per_day"] = json!(10);
    let rows = json!({ "urgent": [row], "deputy": {},
        "wakes": { "rows": [wakes], "gather_minutes": 0 } });
    rules.doc_create("doc.rules.rules", rows).await.unwrap();

    let daemon = Daemon(command(&["serve"]).spawn().unwrap());
    let coordinator = connect("coordinator").await.unwrap();
    let operator = connect("operator").await.unwrap();
    let publish = async |file: &str, id: &str| {
        let path = format!("coordinator/evt.coordinator.decision.v2.examples/ok/{file}.json");
        let example: Value = serde_json::from_str(&CONTRACTS[&path]).unwrap();
        let mut draft = Draft::new("evt.coordinator.decision", example["body"].clone()).id(id);
        draft.v = 2;
        draft.about = Some(serde_json::from_value(example["env"]["about"].clone()).unwrap());
        coordinator.publish(draft).await.unwrap();
    };
    publish("assign", "route-0").await;
    let mut writes = operator
        .doc_watch("doc.notifier.item.route-1")
        .await
        .unwrap();
    publish("escalate-review-route", "route-1").await;

    // The channel refuses it once, and takes it the second time.
    let sent = until(&mut writes, "sent").await;
    let title = "demo#12 (#40) needs a decision: no route for stage review: every account in \
                 the mix offers a family that wrote the change";
    let link = "https://forge.example/o/demo/issues/40";
    assert_eq!(
        (&sent["title"], &sent["link"]),
        (&json!(title), &json!(link))
    );
    assert_eq!(sent["channel"], "ntfy");
    // The deputy got its note, and the item names it.
    let mut item = sent;
    while item["wake"].is_null() {
        item = writes.next().await.unwrap().unwrap().value;
    }
    let request = (title.to_owned(), format!("{title}\n{link}\n"));
    assert_eq!(
        requests.try_iter().collect::<Vec<_>>(),
        [request.clone(), request]
    );

    // After a restart it is not sent again: the next request is the next escalation's.
    drop(daemon);
    let _daemon = Daemon(command(&["serve"]).spawn().unwrap());
    let mut writes = operator
        .doc_watch("doc.notifier.item.route-2")
        .await
        .unwrap();
    publish("escalate", "route-2").await;
    until(&mut writes, "sent").await;
    let next: Vec<_> = requests.try_iter().map(|(title, _)| title).collect();
    assert_eq!(
        next,
        ["hgl-ai#2385 needs a decision: controller handles this note"]
    );
    let items = operator.doc_keys("doc.notifier.item.").await.unwrap();
    assert_eq!(
        items,
        ["doc.notifier.item.route-1", "doc.notifier.item.route-2"]
    );

    // A report goes with the notifier's own key, and covers the events since the start.
    let post = ["report", "post", "--from", "seat-a", "--body", "## Landed"];
    let posted = command(&post).output().unwrap();
    assert_eq!(String::from_utf8(posted.stdout).unwrap(), "seq 1\n");
    let listed = command(&["report", "list", "--json"]).output().unwrap();
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        (&listed["sender"], &listed["reports"][0]["body"]),
        (&json!("seat-a"), &json!("## Landed"))
    );

    // The operator's commands: the wakes, the ways, and one that the unit refuses.
    let wakes = command(&["wakes"]).output().unwrap();
    let text = String::from_utf8(wakes.stdout).unwrap();
    let row = "evt.coordinator.decision action=escalate state=applied (beside): ";
    assert!(text.contains(row), "{text}");
    let ways = command(&["override"]).output().unwrap();
    assert_eq!(String::from_utf8(ways.stdout).unwrap(), "skip\nunskip\n");
    let refused = command(&["override", "skip", "route-2", "--reason", "a test"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
}
