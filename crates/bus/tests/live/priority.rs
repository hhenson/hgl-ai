//! Live JetStream regressions for priority dispatch after a seat restart.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hgl_ai_bus::{Bus, Delivery, Inbox, InboxOptions};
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

async fn collect_deliveries(inbox: &mut Inbox, count: usize) -> Vec<Delivery> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut deliveries = Vec::new();
    while deliveries.len() < count {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out collecting deliveries");
        // A single delivery per pull also exercises partial batches deterministically.
        let batch = inbox.fetch(1, remaining).await.unwrap();
        assert!(!batch.is_empty(), "timed out collecting deliveries");
        deliveries.extend(batch);
    }
    deliveries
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
async fn startup_waits_a_bounded_time_after_prior_holder_ack() {
    let Some(hub) = Hub::start() else { return };
    let bus = Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = Seat::new("r1").unwrap();
    let opts = InboxOptions {
        ack_wait: Duration::from_secs(1),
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
        inbox.startup_pending(),
        1,
        "an old ack is not mistaken for a redelivery"
    );
    tokio::time::sleep(Duration::from_millis(1350)).await;
    assert_eq!(
        inbox.startup_pending(),
        0,
        "the window must end even when the prior holder acks"
    );
    fresh.ack().await.unwrap();
}

#[tokio::test]
async fn startup_barrier_times_out_after_out_of_order_old_ack() {
    let Some(hub) = Hub::start() else { return };
    let bus = Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = Seat::new("r1").unwrap();
    let opts = InboxOptions {
        ack_wait: Duration::from_secs(2),
        ..Default::default()
    };
    let mut old_inbox = bus.inbox_with(&seat, opts).await.unwrap();
    for body in ["one", "two", "three"] {
        bus.send(&Note::new(
            Seat::new("controller").unwrap(),
            seat.clone(),
            Kind::Note,
            body,
        ))
        .await
        .unwrap();
    }
    let old = collect_deliveries(&mut old_inbox, 3).await;
    let mut old_ids: Vec<_> = old.iter().map(|delivery| delivery.seq).collect();
    old_ids.sort_unstable();
    old_ids.dedup();
    assert_eq!(old_ids.len(), 3, "original deliveries must be distinct");
    let opened_at = Instant::now();
    let mut inbox = bus.inbox_with(&seat, opts).await.unwrap();
    old[0].nak(Duration::ZERO).await.unwrap();
    old[1].nak(Duration::ZERO).await.unwrap();
    let held = collect_deliveries(&mut inbox, 2).await;
    let mut held_ids: Vec<_> = held.iter().map(|delivery| delivery.seq).collect();
    held_ids.sort_unstable();
    let mut expected_ids = vec![old[0].seq, old[1].seq];
    expected_ids.sort_unstable();
    assert_eq!(held_ids, expected_ids, "expected the two NAKed deliveries");
    old[2].ack().await.unwrap();
    assert_eq!(inbox.startup_pending(), 1);
    tokio::time::sleep(Duration::from_millis(2400)).await;
    assert_eq!(inbox.startup_pending(), 0, "the barrier must not wedge");
    assert!(opened_at.elapsed() >= opts.ack_wait);
    for delivery in held {
        delivery.ack().await.unwrap();
    }
}

#[tokio::test]
async fn late_old_priority_delivery_is_received_before_the_bound() {
    let Some(hub) = Hub::start() else { return };
    let bus = Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = Seat::new("r1").unwrap();
    let opts = InboxOptions {
        ack_wait: Duration::from_secs(3),
        ..Default::default()
    };
    let mut previous = bus.inbox_with(&seat, opts).await.unwrap();
    let mut high = Note::new(
        Seat::new("controller").unwrap(),
        seat.clone(),
        Kind::Note,
        "high",
    );
    high.priority = hgl_ai_proto::NotePriority::High;
    bus.send(&high).await.unwrap();
    let old = previous
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut current = bus.inbox_with(&seat, opts).await.unwrap();
    bus.send(&Note::new(
        Seat::new("controller").unwrap(),
        seat.clone(),
        Kind::Note,
        "normal",
    ))
    .await
    .unwrap();
    let normal = current
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(current.startup_pending(), 1);
    old.nak(Duration::ZERO).await.unwrap();
    let late = current
        .fetch(1, Duration::from_secs(5))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(late.seq, old.seq);
    assert_eq!(late.note.priority, hgl_ai_proto::NotePriority::High);
    assert_eq!(
        current.startup_pending(),
        0,
        "the older high-priority note was received before selection"
    );
    late.ack().await.unwrap();
    normal.ack().await.unwrap();
}
