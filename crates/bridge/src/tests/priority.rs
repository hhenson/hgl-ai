//! Priority dispatch wakes promptly even when the inbox normally waits much longer.

use super::*;
use crate::{BusApi, InboxApi};

#[tokio::test(start_paused = true)]
async fn backlog_batches_allow_ack_extensions_and_lease_loss() {
    let mut h = harness();
    h.opts.in_progress_every = Duration::from_secs(10);
    h.bus.delay_ended_reads(Duration::from_secs(1));
    let seat = Arc::new(crate::SeatRt::new(h.cfg.seats[0].clone(), Arc::default()));
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let count = 4 * crate::DELIVERY_BATCH;
    let seqs: Vec<_> = (0..count)
        .map(|i| {
            h.bus
                .push("w1", note(Kind::Assign, "w1", i as u64 + 1, "backlog"))
        })
        .collect();
    let (tx, rx) = tokio::sync::mpsc::channel(count);
    let mut inbox = h.bus.inbox(seat.name()).await.unwrap();
    for d in inbox.fetch(count, Duration::ZERO).await.unwrap() {
        tx.try_send(Some(d))
            .unwrap_or_else(|_| panic!("buffer the backlog"));
    }
    let (sync_tx, _sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (fetch_stop, mut stopped) = watch::channel(false);
    let fetcher = tokio::spawn(async move {
        crate::down(&mut stopped).await;
        drop(tx);
    });
    let (_control, state) = watch::channel(RunState::Serving);
    let serving = bridge.serve_inbox(&seat, state, rx, sync_tx, fetch_stop, fetcher);
    tokio::pin!(serving);

    // Step the lookups through a full batch while the inbox stays nonempty.
    assert!(futures::poll!(&mut serving).is_pending());
    for _ in 0..crate::DELIVERY_BATCH {
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut serving).is_pending());
    }
    assert!(
        h.bus.progressed(seqs[0]),
        "the ACK extension ran during the backlog"
    );
    assert!(h.bus.events(seqs[count - 1]).is_empty());

    seat.lost.send_replace(true);
    assert_eq!(serving.await.lost, Some(false));
    for seq in seqs {
        assert!(h.bus.events(seq).contains(&Ev::Nak(h.opts.nak_delay)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_wakes_a_long_idle_fetch() {
    let mut h = harness();
    // A full idle fetch would outlast eventually(), even on a slow builder.
    h.opts.fetch_wait = Duration::from_secs(120);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push("w1", note(Kind::Assign, "w1", 7, "work"));
    eventually("sync wakes the fetcher and the assignment is acked", || {
        h.bus.events(seq) == [Ev::Ack]
    })
    .await;
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn followup_turns_precede_high_priority_new_work() {
    let h = harness();
    let gate = h.calls.join("go");
    h.script("codex", &format!("case \"$(pwd)\" in *demo-11*) while [ ! -e '{}' ]; do sleep 0.05; done;; esac\ncat '{}'", gate.display(), fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    eventually("busy turn", || h.calls("codex").len() == 1).await;
    let mut high = note(Kind::Assign, "w1", 12, "new");
    high.priority = hgl_ai_proto::NotePriority::High;
    let new = h.bus.push("w1", high);
    let followup = h.bus.push("w1", note(Kind::Sendback, "w1", 13, "sendback"));
    eventually("both queued", || {
        h.bus.progressed(new) && h.bus.progressed(followup)
    })
    .await;
    std::fs::write(&gate, "go").unwrap();
    eventually("all acked", || {
        h.bus.events(busy) == [Ev::Ack]
            && h.bus.events(new) == [Ev::Ack]
            && h.bus.events(followup) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert!(calls[1].cwd.contains("demo-13"), "{}", calls[1].cwd);
    assert!(calls[2].cwd.contains("demo-12"), "{}", calls[2].cwd);
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rereview_precedes_high_priority_new_review() {
    let h = harness();
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let gate = h.calls.join("go");
    h.script("claude", &format!("case \"$(pwd)\" in *demo-11*) while [ ! -e '{}' ]; do sleep 0.05; done;; esac\ncat '{}'", gate.display(), fixture("claude-ok.jsonl")));
    let (tx, j) = h.start(&["r1"]);
    let review = |issue| {
        let mut n = note(Kind::Review, "r1", issue, "review");
        n.head = Some(head.clone());
        n
    };
    let first = h.bus.push("r1", review(13));
    eventually("first review", || h.bus.events(first) == [Ev::Ack]).await;
    let busy = h.bus.push("r1", review(11));
    eventually("busy turn", || h.calls("claude").len() == 2).await;
    let mut high = review(12);
    high.priority = hgl_ai_proto::NotePriority::High;
    let new = h.bus.push("r1", high);
    let again = h.bus.push("r1", review(13));
    eventually("both queued", || {
        h.bus.progressed(new) && h.bus.progressed(again)
    })
    .await;
    std::fs::write(&gate, "go").unwrap();
    eventually("all acked", || {
        h.bus.events(busy) == [Ev::Ack]
            && h.bus.events(new) == [Ev::Ack]
            && h.bus.events(again) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("claude");
    assert!(calls[2].cwd.contains("demo-13-review"), "{}", calls[2].cwd);
    assert!(calls[3].cwd.contains("demo-12-review"), "{}", calls[3].cwd);
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_drops_a_queued_high_priority_turn() {
    let h = harness();
    let gate = h.calls.join("go");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done\ncat '{}'",
            gate.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    eventually("busy turn", || h.calls("codex").len() == 1).await;
    let mut high = note(Kind::Assign, "w1", 12, "moot");
    high.priority = hgl_ai_proto::NotePriority::High;
    let pending = h.bus.push("w1", high);
    let closed = h.bus.push("w1", note(Kind::Closed, "w1", 12, "closed"));
    eventually("closed acked", || h.bus.events(closed) == [Ev::Ack]).await;
    assert_eq!(h.bus.events(pending), [Ev::Ack]);
    std::fs::write(&gate, "go").unwrap();
    eventually("busy acked", || h.bus.events(busy) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn grouped_notes_keep_stream_order_after_late_delivery() {
    let h = harness();
    let gate = h.calls.join("go");
    h.script("codex", &format!("case \"$(pwd)\" in *demo-11*) while [ ! -e '{}' ]; do sleep 0.05; done;; esac\ncat '{}'", gate.display(), fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    eventually("busy turn", || h.calls("codex").len() == 1).await;
    let older = note(Kind::Assign, "w1", 12, "older-marker");
    let a = h.bus.push("nobody", older.clone());
    let b = h
        .bus
        .push("w1", note(Kind::Question, "w1", 12, "newer-marker"));
    eventually("newer queued", || h.bus.progressed(b)).await;
    h.bus.redeliver("w1", a, older);
    eventually("older queued", || h.bus.progressed(a)).await;
    std::fs::write(&gate, "go").unwrap();
    eventually("both acked", || {
        h.bus.events(busy) == [Ev::Ack]
            && h.bus.events(a) == [Ev::Ack]
            && h.bus.events(b) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert!(
        calls[1].stdin.find("older-marker").unwrap() < calls[1].stdin.find("newer-marker").unwrap()
    );
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_drains_all_batches_before_selecting_or_starting_closed_tasks() {
    let mut h = harness();
    h.opts.fetch_max = 2;
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    h.script(
        "claude",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done\ncat '{}'",
            h.calls.join("go").display(),
            fixture("claude-ok.jsonl")
        ),
    );
    for i in 1..=70 {
        let mut n = note(Kind::Review, "r1", i, "normal");
        n.head = Some(head.clone());
        h.bus.push("r1", n);
    }
    let mut high = note(Kind::Review, "r1", 99, "high");
    high.head = Some(head.clone());
    high.priority = hgl_ai_proto::NotePriority::High;
    let high_seq = h.bus.push("r1", high);
    let mut moot = note(Kind::Review, "r1", 88, "moot");
    moot.head = Some(head);
    let moot_seq = h.bus.push("r1", moot);
    let closed = h.bus.push("r1", note(Kind::Closed, "r1", 88, "closed"));
    let (tx, j) = h.start(&["r1"]);
    eventually("closed processed before starting", || {
        h.bus.events(closed) == [Ev::Ack]
    })
    .await;
    eventually("priority turn started", || !h.calls("claude").is_empty()).await;
    assert!(h.calls("claude")[0].cwd.contains("demo-99-review"));
    assert_eq!(h.bus.events(moot_seq), [Ev::Ack]);
    assert!(!h.work().join("r1/demo-88-review").exists());
    assert!(h.bus.events(high_seq).is_empty());
    std::fs::write(h.calls.join("go"), "go").unwrap();
    eventually("priority acked", || h.bus.events(high_seq) == [Ev::Ack]).await;
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unauthorized_high_priority_does_not_reorder_a_seat() {
    let h = harness();
    let gate = h.calls.join("go");
    h.script("codex", &format!("case \"$(pwd)\" in *demo-11*) while [ ! -e '{}' ]; do sleep 0.05; done;; esac\ncat '{}'", gate.display(), fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    eventually("busy", || h.calls("codex").len() == 1).await;
    let normal = h.bus.push("w1", note(Kind::Assign, "w1", 12, "normal"));
    let mut forged = note(Kind::Assign, "w1", 13, "forged");
    forged.sender = seat("w1");
    forged.priority = hgl_ai_proto::NotePriority::High;
    let high = h.bus.push("w1", forged);
    eventually("queued", || {
        h.bus.progressed(normal) && h.bus.progressed(high)
    })
    .await;
    std::fs::write(gate, "go").unwrap();
    eventually("finished", || {
        h.bus.events(busy) == [Ev::Ack]
            && h.bus.events(normal) == [Ev::Ack]
            && h.bus.events(high) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert!(calls[1].cwd.contains("demo-12"));
    assert!(calls[2].cwd.contains("demo-13"));
    stop(tx, j).await;
}

#[test]
fn high_priority_is_visible_in_bridge_headers() {
    let mut n = note(Kind::Assign, "w1", 4, "work");
    let normal = crate::describe_note(4, &n);
    assert!(!normal.contains("priority="));
    n.priority = hgl_ai_proto::NotePriority::High;
    assert!(crate::describe_note(4, &n).contains(" priority=high "));
}

/// Hold a real JetStream delivery inside a fetch until the test releases it.
struct GatedInbox {
    inner: hgl_ai_bus::Inbox,
    calls: usize,
    acquired: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl crate::InboxApi for GatedInbox {
    type Delivery = hgl_ai_bus::Delivery;

    fn startup_pending(&self) -> usize {
        self.inner.startup_pending()
    }
    fn startup_time_left(&self) -> Duration {
        self.inner.startup_time_left()
    }

    async fn fetch(
        &mut self,
        max: usize,
        wait: Duration,
    ) -> hgl_ai_bus::Result<Vec<Self::Delivery>> {
        // One note per pull makes the first handoff and the blocked second pull deterministic.
        let ds = self.inner.fetch(max.min(1), wait).await?;
        if !ds.is_empty() {
            self.calls += 1;
        }
        if self.calls == 2 && !ds.is_empty() {
            self.acquired.notify_one();
            self.release.notified().await;
        }
        Ok(ds)
    }
}

pub(super) struct LiveHub {
    child: std::process::Child,
    _dir: tempfile::TempDir,
    pub(super) url: String,
    pub(super) token: String,
}

impl LiveHub {
    #[cfg(feature = "integration-tests")]
    pub(super) fn pid(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn start() -> Option<Self> {
        let Some(bin) = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|p| p.join("nats-server"))
            .find(|p| p.is_file())
        else {
            eprintln!("skipped: nats-server is not on PATH");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let token = format!("wake{}", std::process::id());
        let child = std::process::Command::new(bin)
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "--auth", &token])
            .arg("-sd")
            .arg(dir.path().join("store"))
            .arg("--ports_file_dir")
            .arg(dir.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let ports = dir.path().join(format!("nats-server_{}.ports", child.id()));
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let url = loop {
            let found = std::fs::read_to_string(&ports)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v["nats"][0].as_str().map(str::to_owned));
            if let Some(url) = found {
                break url;
            }
            assert!(
                std::time::Instant::now() < deadline,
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

impl Drop for LiveHub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn live_control_close_bounds_delivery_processing_and_returns_held_notes() {
    let Some(hub) = LiveHub::start() else { return };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let mut h = harness();
    h.opts.nak_delay = Duration::ZERO;
    let seat = Arc::new(crate::SeatRt::new(h.cfg.seats[0].clone(), Arc::default()));
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let mut inbox = bus.inbox(seat.name()).await.unwrap();
    let buffered = 4 * crate::DELIVERY_BATCH;
    // The first note must survive shutdown. Processing one of the following
    // notes ACKs it as moot, so the restart can count work done after shutdown.
    let mut sent = Vec::new();
    for i in 0..2 * buffered {
        let issue = if i == 0 { 7 } else { 8 };
        let n = note(Kind::Assign, "w1", issue, &format!("backlog {i}"));
        sent.push(bus.send(&n).await.unwrap().seq);
    }
    let moot = TaskKey {
        repo: "demo".into(),
        issue: 8,
    };
    bus.ended_put(seat.name(), &moot, sent.last().unwrap() + 1)
        .await
        .unwrap();

    let (tx, rx) = tokio::sync::mpsc::channel(buffered);
    let deliveries = inbox.fetch(buffered, Duration::ZERO).await.unwrap();
    assert_eq!(deliveries.len(), buffered);
    for d in deliveries {
        tx.try_send(Some(d))
            .unwrap_or_else(|_| panic!("buffer the backlog"));
    }
    let (sync_tx, sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (fetch_stop, stopped) = watch::channel(false);
    let fetcher = tokio::spawn(crate::fetch_inbox(
        seat.name().clone(),
        tx.clone(),
        sync_rx,
        stopped,
        inbox,
        (8, Duration::ZERO),
        watch::channel(true).1,
    ));
    let (control, state) = watch::channel(RunState::Serving);
    let serving = bridge
        .clone()
        .serve_inbox(&seat, state, rx, sync_tx, fetch_stop, fetcher);
    tokio::pin!(serving);
    // This runtime cannot service the first note's KV lookup during this poll.
    // Close control during that lookup, with the backlog already in the channel.
    assert!(futures::poll!(&mut serving).is_pending());
    assert_eq!(tx.capacity(), 1);
    drop(control);
    drop(tx);
    serving.await;

    let mut restarted = bus.inbox(seat.name()).await.unwrap();
    let remaining = restarted.fetch(sent.len(), Duration::ZERO).await.unwrap();
    assert_eq!(
        restarted.startup_pending(),
        0,
        "no delivery was left in flight"
    );
    let mut recovered: Vec<_> = remaining.iter().map(|d| d.seq).collect();
    recovered.sort_unstable();
    let processed = sent.len() - recovered.len();
    assert!(
        processed <= crate::DELIVERY_BATCH,
        "processed {processed} deliveries after shutdown was requested"
    );
    assert_eq!(recovered[0], sent[0]);
    assert_eq!(recovered[1..], sent[processed + 1..]);
    for d in remaining {
        if d.seq <= sent[buffered - 1] {
            assert!(d.delivered > 1, "held delivery {} was returned", d.seq);
        }
        d.ack().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_wakeup_does_not_cancel_a_fetch_holding_a_closed_note() {
    let Some(hub) = LiveHub::start() else { return };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = seat("r1");
    let inbox = bus.inbox(&seat).await.unwrap();
    let acquired = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let inbox = GatedInbox {
        inner: inbox,
        calls: 0,
        acquired: acquired.clone(),
        release: release.clone(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (sync_tx, sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stopped) = watch::channel(false);
    let mut review = note(Kind::Review, "r1", 7, "review");
    review.head = Some("a".repeat(40));
    bus.send(&review).await.unwrap();
    let task = tokio::spawn(crate::fetch_inbox(
        seat.clone(),
        tx,
        sync_rx,
        stopped,
        inbox,
        (8, Duration::from_secs(30)),
        watch::channel(true).1,
    ));
    let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first.note.kind, Kind::Review);
    bus.send(&note(Kind::Closed, "r1", 7, "closed"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), acquired.notified())
        .await
        .expect("closed note acquired by the second fetch");
    sync_tx.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err(),
        "no catch-up marker while a fetch holds the ending"
    );
    release.notify_one();
    let closed = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(closed.note.kind, Kind::Closed);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    first.ack().await.unwrap();
    closed.ack().await.unwrap();
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_fetch_returns_held_delivery_when_receiver_disappears() {
    let Some(hub) = LiveHub::start() else { return };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = seat("r1");
    let inbox = bus.inbox(&seat).await.unwrap();
    let acquired = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let inbox = GatedInbox {
        inner: inbox,
        calls: 0,
        acquired: acquired.clone(),
        release: release.clone(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (_sync_tx, sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop, stopped) = watch::channel(false);
    bus.send(&note(Kind::Note, "r1", 7, "first")).await.unwrap();
    let task = tokio::spawn(crate::fetch_inbox(
        seat.clone(),
        tx,
        sync_rx,
        stopped,
        inbox,
        (8, Duration::from_secs(30)),
        watch::channel(true).1,
    ));
    let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    first.ack().await.unwrap();
    bus.send(&note(Kind::Closed, "r1", 7, "closed"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), acquired.notified())
        .await
        .expect("ending acquired");
    drop(rx);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    let mut inbox = bus.inbox(&seat).await.unwrap();
    let again = inbox.fetch(1, Duration::from_secs(5)).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].note.kind, Kind::Closed);
    assert!(again[0].delivered > 1, "the held delivery was NAKed");
    again[0].ack().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_shutdown_waits_for_inflight_fetch_and_hands_back_its_delivery() {
    let Some(hub) = LiveHub::start() else { return };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = seat("r1");
    let inbox = bus.inbox(&seat).await.unwrap();
    let acquired = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let inbox = GatedInbox {
        inner: inbox,
        calls: 0,
        acquired: acquired.clone(),
        release: release.clone(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (_sync_tx, sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stopped) = watch::channel(false);
    bus.send(&note(Kind::Note, "r1", 7, "first")).await.unwrap();
    let task = tokio::spawn(crate::fetch_inbox(
        seat.clone(),
        tx,
        sync_rx,
        stopped,
        inbox,
        (8, Duration::from_secs(30)),
        watch::channel(true).1,
    ));
    let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    first.ack().await.unwrap();
    bus.send(&note(Kind::Closed, "r1", 7, "closed"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), acquired.notified())
        .await
        .expect("ending acquired");
    stop.send_replace(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !task.is_finished(),
        "shutdown must not cancel the in-flight fetch"
    );
    release.notify_one();
    let closed = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(closed.note.kind, Kind::Closed);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    closed.nak(Duration::ZERO).await.unwrap();
    let mut inbox = bus.inbox(&seat).await.unwrap();
    let again = inbox.fetch(1, Duration::from_secs(5)).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].note.kind, Kind::Closed);
    again[0].ack().await.unwrap();
}
