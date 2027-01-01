//! hgl-ai#5172. The handover of bridge's integration test with real roles, cap and tree.
use super::*;
use rustix::process::{Pid, PidfdFlags, Signal, kill_process, pidfd_open, pidfd_send_signal};
use std::io::Write;
use tokio::{
    io::{AsyncReadExt, unix::AsyncFd},
    net::unix::pipe,
};

#[tokio::test]
async fn a_restarted_bridge_recovers_only_its_own_capped_run() {
    rehearse("impl", "workers").await;
}

/// Record the state at entry to tree, before it can touch the checkout. The old
/// turn stays gated through recovery, so no other turn can be making a tree then.
pub(super) fn install(place: &Place) {
    let bin = place.tree().join("units/tree/bin");
    let front = bin.join("hgl-ai-tree");
    fs::rename(&front, bin.join("tree")).unwrap();
    let script = format!(
        r#"#!/bin/sh
session='{}'
case "$1 $2" in
  'tree make'|'tree remove')
    if [ -f "$session/live.13" ]; then
      flock -n "$session/live.13" true || echo early >>"$session/early"
      echo "$2" >>"$session/recovered"
    fi ;;
esac
exec '{}' "$@"
"#,
        place.session.display(),
        bin.join("tree").display(),
    );
    put(&front, &script, 0o755);
    put(
        &place.home.join(".gitconfig"),
        "[user]\nname = Fixture\nemail = fixture@example.invalid\n",
        0o600,
    );
    fs::create_dir_all(&place.session).unwrap();
}

fn worker(issue: u64) -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: "demo".into(),
        issue,
    }
}

async fn note(coordinator: &NatsHub, issue: u64, kind: &str, id: &str) {
    let about = About {
        repo: Some("demo".into()),
        issue: Some(issue),
        ..Default::default()
    };
    let draft = Draft::new(kind, json!({"text":"work"})).id(id).about(about);
    coordinator
        .send_note_to(&worker(issue), draft)
        .await
        .unwrap();
}

/// The adaptor signals readiness from inside cap. Keep the other end open so
/// releasing a gate, including on a test failure, never waits for a reader.
struct Gate(fs::File);

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = self.0.write_all(b"go\n");
    }
}

async fn capped(place: &Place, coordinator: &NatsHub, events: &mut Events, issue: u64) -> Gate {
    let ready = place.session.join(format!("ready.{issue}"));
    let go = place.session.join(format!("go.{issue}"));
    assert!(
        Command::new("mkfifo")
            .args([&ready, &go])
            .status()
            .unwrap()
            .success()
    );
    let mut reader = pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(ready)
        .unwrap();
    let gate = Gate(fs::File::options().read(true).write(true).open(go).unwrap());
    let id = format!("capped-{issue}");
    eprintln!("sending {id}");
    note(coordinator, issue, "note.assign", &id).await;
    eprintln!("waiting for {id} to reach its gate inside cap");
    tokio::select! {
        byte = reader.read_u8() => assert_eq!(byte.unwrap(), b'x'),
        end = ended(events, &id) => panic!("turn ended before the gate: {end}"),
    }
    gate
}

fn running(place: &Place, issue: u64) -> bool {
    let file = fs::File::options()
        .write(true)
        .open(place.session.join(format!("live.{issue}")))
        .unwrap();
    match file.try_lock() {
        Ok(()) => false,
        Err(fs::TryLockError::WouldBlock) => true,
        Err(e) => panic!("{e}"),
    }
}

async fn ended(events: &mut Events, id: &str) -> Value {
    eprintln!("waiting for the end of {id}");
    events
        .until("evt.bridge.turn", |b| {
            b["notes"][0]["id"] == id && b["phase"] != "started"
        })
        .await
        .body
}

pub(super) async fn handover(
    place: &Place,
    operator: &NatsHub,
    coordinator: &NatsHub,
    events: &mut Events,
    first: &mut Child,
    start: impl Fn() -> Child,
) {
    eprintln!("waiting for the first bridge to start");
    events.until("evt.bridge.up", |_| true).await;
    for (key, value) in [
        ("models", json!({MODEL: {"family": "claude"}})),
        (
            "accounts",
            json!({ACCOUNT: {"host": HOST, "user": user(), "runtime": "claude"}}),
        ),
        (
            "mix",
            json!([{"role":"impl","class":"standard",
            "models":[{"model":MODEL,"accounts":[ACCOUNT]}]}]),
        ),
    ] {
        let body = json!({"key":key,"value":value,"by":"lead","reason":"set up"});
        let reply = ask(operator, "req.rules.set", body).await;
        assert_eq!(reply["state"], "done", "{key}: {reply}");
    }
    for issue in [12, 13] {
        let bind = json!({"worker":worker(issue),"number":1,"account":ACCOUNT,
            "model":MODEL,"host":HOST,"step":format!("dec-{issue}")});
        let reply = ask(coordinator, "req.bridge.bind", bind).await;
        assert_eq!(reply["state"], "done", "{reply}");
    }
    let old = capped(place, coordinator, events, 12).await;
    let mut second = start();
    eprintln!("waiting for the second bridge to start on standby");
    events.until("evt.bridge.up", |_| true).await;
    kill_process(
        Pid::from_raw(first.id().unwrap() as i32).unwrap(),
        Signal::TERM,
    )
    .unwrap();
    eprintln!("waiting for the second bridge to take over after TERM");
    events.until("evt.bridge.up", |_| true).await;
    let new = capped(place, coordinator, events, 13).await;

    // Closing the bridge's pipes alone lets roles finish its round. Kill its
    // turn process too, as on a crash that leaves only the capped run behind.
    let pid = fs::read_to_string(place.root.join("bridge/roles.pid")).unwrap();
    let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
    let fd = pidfd_open(pid, PidfdFlags::empty()).unwrap();
    // SAFETY: AsyncFd owns the pidfd until deregistration.
    let role = unsafe { AsyncFd::register(fd) }.unwrap();
    eprintln!("waiting for the second bridge to exit after SIGKILL");
    second.kill().await.unwrap();
    pidfd_send_signal(role.get_ref(), Signal::KILL).unwrap();
    eprintln!("waiting for the roles process of demo#13 to exit after SIGKILL");
    let _ready = role.readable().await.unwrap();
    assert!(running(place, 13));
    let mut third = start();
    eprintln!("waiting for the restarted bridge to come up");
    events.until("evt.bridge.up", |_| true).await;
    // The worker can take the closure while its tree is held. The bridge
    // keeps the claim while the run lives (claims.rs) and publishes the
    // interrupted writer's end only after its round end (work.rs, recover).
    // Waiting for that end before releasing the gate would deadlock.
    eprintln!("sending the closure of demo#13");
    note(coordinator, 13, "note.closed", "over-13").await;
    eprintln!("waiting for the restarted bridge to take over-13");
    events
        .until("evt.bridge.note", |b| {
            b["note"] == "over-13" && b["state"] == "taken"
        })
        .await;
    assert!(running(place, 13));
    assert!(!place.session.join("recovered").exists());
    drop(new);
    let cut = ended(events, "capped-13").await;
    assert_eq!(cut["phase"], "failed", "{cut}");
    assert_eq!(cut["ending"]["kind"], "restart", "{cut}");
    let closed = ended(events, "over-13").await;
    assert_eq!(closed["outcome"], "clean", "{closed}");
    assert!(place.said("recovered").contains("remove"));
    assert!(!place.session.join("early").exists());
    assert!(!running(place, 13));
    assert_eq!(place.said("finished.13"), "go\n");
    assert!(running(place, 12));
    assert!(!events.1.iter().any(|m| m.env.kind == "evt.bridge.turn"
        && m.body["notes"][0]["id"] == "capped-12"
        && m.body["phase"] != "started"));
    drop(old);
    let done = ended(events, "capped-12").await;
    assert_eq!(done["outcome"], "clean", "{done}");
    assert_eq!(place.said("finished.12"), "go\n");
    eprintln!("waiting for the first bridge to finish draining");
    assert!(first.wait().await.unwrap().success());
    eprintln!("waiting for the restarted bridge to exit");
    third.kill().await.unwrap();
}
