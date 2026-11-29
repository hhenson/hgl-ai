//! Live JetStream regressions for priority dispatch after a seat restart.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hgl_ai_bus::{Bus, InboxOptions};
use hgl_ai_proto::{Kind, Note, Seat};

struct Hub {
    child: Child,
    _dir: tempfile::TempDir,
    url: String,
    token: String,
}

impl Hub {
    fn start() -> Option<Self> {
        let bin = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|p| p.join("nats-server"))
            .find(|p| p.is_file());
        let Some(bin) = bin else {
            eprintln!("skipped: nats-server is not on PATH");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let token = format!("priority{}", std::process::id());
        let child = Command::new(bin)
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "--auth", &token])
            .arg("-sd")
            .arg(dir.path().join("store"))
            .arg("--ports_file_dir")
            .arg(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ports: PathBuf = dir.path().join(format!("nats-server_{}.ports", child.id()));
        let deadline = Instant::now() + Duration::from_secs(15);
        let url = loop {
            let found = std::fs::read_to_string(&ports)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v["nats"][0].as_str().map(str::to_owned));
            if let Some(url) = found {
                break url;
            }
            assert!(
                Instant::now() < deadline,
                "nats-server did not report its port"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        Some(Self {
            child,
            _dir: dir,
            url,
            token,
        })
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn a_newer_redelivery_does_not_clear_an_older_startup_delivery() {
    let Some(hub) = Hub::start() else { return };
    let bus = Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = Seat::new("r1").unwrap();
    let opts = InboxOptions {
        ack_wait: Duration::from_secs(30),
        ..Default::default()
    };
    let mut old_inbox = bus.inbox_with(&seat, opts).await.unwrap();
    let new_note = |body| {
        Note::new(
            Seat::new("controller").unwrap(),
            seat.clone(),
            Kind::Note,
            body,
        )
    };
    bus.send(&new_note("old")).await.unwrap();
    let old = old_inbox
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut inbox = bus.inbox_with(&seat, opts).await.unwrap();
    assert_eq!(inbox.startup_pending(), 1);
    bus.send(&new_note("new")).await.unwrap();
    let fresh = inbox
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(fresh.note.body, "new\n");
    fresh.nak(Duration::ZERO).await.unwrap();
    let again = inbox
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(again.seq, fresh.seq);
    assert!(again.delivered > 1);
    assert_eq!(
        inbox.startup_pending(),
        1,
        "the unseen old delivery still blocks startup"
    );
    old.ack().await.unwrap();
    again.ack().await.unwrap();
}

#[tokio::test]
async fn startup_reconciles_a_prior_holder_ack_with_newer_notes_held() {
    let Some(hub) = Hub::start() else { return };
    let bus = Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = Seat::new("r1").unwrap();
    let opts = InboxOptions {
        ack_wait: Duration::from_secs(30),
        ..Default::default()
    };
    let mut old_inbox = bus.inbox_with(&seat, opts).await.unwrap();
    let note = |body| {
        Note::new(
            Seat::new("controller").unwrap(),
            seat.clone(),
            Kind::Note,
            body,
        )
    };
    bus.send(&note("old")).await.unwrap();
    let old = old_inbox
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut inbox = bus.inbox_with(&seat, opts).await.unwrap();
    assert_eq!(inbox.startup_pending(), 1);
    bus.send(&note("new")).await.unwrap();
    let fresh = inbox
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    old.ack().await.unwrap();
    assert_eq!(
        inbox.reconcile_startup().await.unwrap(),
        0,
        "the old holder's ack settles startup even with a newer note held"
    );
    fresh.ack().await.unwrap();
}
