//! Priority dispatch wakes promptly even when the inbox normally waits much longer.

use super::*;
use hgl_ai_bridge::bus::{InboxApi, InboxBus};

#[tokio::test(start_paused = true)]
async fn a_cancelled_pull_does_not_cancel_a_scheduled_redelivery() {
    use hgl_ai_bridge::bus::DeliveryApi;
    let bus = FakeBus::default();
    let seat = seat("w1");
    let mut inbox = bus.inbox(&seat).await.unwrap();
    let seq = bus.push("w1", note(Kind::Assign, "w1", 1, "retry"));
    let first = inbox.fetch(1, Duration::ZERO).await.unwrap().pop().unwrap();
    let tick = Duration::from_millis(1);
    first.nak(10 * tick).await.unwrap();
    {
        let pull = inbox.fetch(1, 100 * tick);
        tokio::pin!(pull);
        assert!(futures::poll!(&mut pull).is_pending());
    }
    let mut next = bus.inbox(&seat).await.unwrap();
    let pull = next.fetch(1, 5 * tick);
    tokio::pin!(pull);
    assert!(futures::poll!(&mut pull).is_pending());
    tokio::time::advance(4 * tick).await;
    assert!(futures::poll!(&mut pull).is_pending());
    tokio::time::advance(tick).await;
    assert!(pull.await.unwrap().is_empty());
    tokio::time::advance(4 * tick).await;
    assert_eq!(bus.queued("w1"), 0);
    tokio::time::advance(tick).await;
    let again = inbox.fetch(1, 10 * tick).await.unwrap().pop().unwrap();
    assert_eq!(again.seq(), seq);
    assert_eq!(again.delivered(), 2);
    again.ack().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn backlog_batches_allow_ack_extensions_and_lease_loss() {
    let mut h = harness();
    h.opts.in_progress_every = Duration::from_secs(10);
    let reads = h.bus.hold_ended_reads();
    let seat = hgl_ai_bridge::testing::new_seat(h.cfg.seats[0].clone());
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let count = 4 * hgl_ai_bridge::testing::DELIVERY_BATCH;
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
        hgl_ai_bridge::down(&mut stopped).await;
        drop(tx);
    });
    let (_control, state) = watch::channel(RunState::Serving);
    let serving =
        hgl_ai_bridge::testing::serve_inbox(bridge, &seat, state, rx, sync_tx, fetch_stop, fetcher);
    tokio::pin!(serving);

    // Step the lookups through a full batch while the inbox stays nonempty.
    assert!(futures::poll!(&mut serving).is_pending());
    for _ in 0..hgl_ai_bridge::testing::DELIVERY_BATCH {
        tokio::time::advance(Duration::from_secs(2)).await;
        reads.add_permits(1);
        assert!(futures::poll!(&mut serving).is_pending());
    }
    assert!(
        h.bus.progressed(seqs[0]),
        "the ACK extension ran during the backlog"
    );
    assert!(h.bus.events(seqs[count - 1]).is_empty());

    hgl_ai_bridge::testing::lose_seat(&seat);
    reads.add_permits(count);
    assert_eq!(serving.await.lost, Some(false));
    for seq in seqs {
        assert!(h.bus.events(seq).contains(&Ev::Nak(h.opts.nak_delay)));
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn sync_wakes_a_long_idle_fetch() {
    let mut h = harness();
    // The sync must interrupt an idle pull.
    h.opts.fetch_wait = Duration::from_secs(120);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push("w1", note(Kind::Assign, "w1", 7, "work"));
    h.bus
        .until("sync wakes the fetcher and the assignment is acked", || {
            h.bus.events(seq) == [Ev::Ack]
        })
        .await;
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn followup_turns_precede_high_priority_new_work() {
    let h = harness();
    let gate = h.calls.join("go");
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("go.started"));
    let release = hgl_ai_test_hub::signal::Gate::new(&gate);
    h.script(
        "codex",
        &format!(
            "case \"$(pwd)\" in *demo-11*) echo ready > '{0}.started'; read -r token < '{0}';; esac\ncat '{1}'",
            gate.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    assert_eq!(started.next().await, "ready");
    let mut high = note(Kind::Assign, "w1", 12, "new");
    high.priority = hgl_ai_proto::NotePriority::High;
    let new = h.bus.push("w1", high);
    let followup = h.bus.push("w1", note(Kind::Sendback, "w1", 13, "sendback"));
    h.bus
        .until("both queued", || {
            h.bus.admitted(new) && h.bus.admitted(followup)
        })
        .await;
    release.release();
    h.bus
        .until("all acked", || {
            h.bus.events(busy) == [Ev::Ack]
                && h.bus.events(new) == [Ev::Ack]
                && h.bus.events(followup) == [Ev::Ack]
        })
        .await;
    let calls = h.calls("codex");
    assert!(calls[1].cwd.contains("demo-13"), "{}", calls[1].cwd);
    assert!(calls[2].cwd.contains("demo-12"), "{}", calls[2].cwd);
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn rereview_precedes_high_priority_new_review() {
    let h = harness();
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let gate = h.calls.join("go");
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("go.started"));
    let release = hgl_ai_test_hub::signal::Gate::new(&gate);
    h.script(
        "claude",
        &format!(
            "case \"$(pwd)\" in *demo-11*) echo ready > '{0}.started'; read -r token < '{0}';; esac\ncat '{1}'",
            gate.display(),
            fixture("claude-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["r1"]);
    let review = |issue| {
        let mut n = note(Kind::Review, "r1", issue, "review");
        n.head = Some(head.clone());
        n
    };
    let first = h.bus.push("r1", review(13));
    h.bus
        .until("first review", || h.bus.events(first) == [Ev::Ack])
        .await;
    let busy = h.bus.push("r1", review(11));
    assert_eq!(started.next().await, "ready");
    let mut high = review(12);
    high.priority = hgl_ai_proto::NotePriority::High;
    let new = h.bus.push("r1", high);
    let again = h.bus.push("r1", review(13));
    h.bus
        .until("both queued", || {
            h.bus.admitted(new) && h.bus.admitted(again)
        })
        .await;
    release.release();
    h.bus
        .until("all acked", || {
            h.bus.events(busy) == [Ev::Ack]
                && h.bus.events(new) == [Ev::Ack]
                && h.bus.events(again) == [Ev::Ack]
        })
        .await;
    let calls = h.calls("claude");
    assert!(calls[2].cwd.contains("demo-13-review"), "{}", calls[2].cwd);
    assert!(calls[3].cwd.contains("demo-12-review"), "{}", calls[3].cwd);
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn closed_drops_a_queued_high_priority_turn() {
    let h = harness();
    let gate = h.calls.join("go");
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("go.started"));
    let release = hgl_ai_test_hub::signal::Gate::new(&gate);
    h.script(
        "codex",
        &format!(
            "echo ready > '{0}.started'; read -r token < '{0}'\ncat '{1}'",
            gate.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    assert_eq!(started.next().await, "ready");
    let mut high = note(Kind::Assign, "w1", 12, "moot");
    high.priority = hgl_ai_proto::NotePriority::High;
    let pending = h.bus.push("w1", high);
    let closed = h.bus.push("w1", note(Kind::Closed, "w1", 12, "closed"));
    h.bus
        .until("closed acked", || h.bus.events(closed) == [Ev::Ack])
        .await;
    assert_eq!(h.bus.events(pending), [Ev::Ack]);
    release.release();
    h.bus
        .until("busy acked", || h.bus.events(busy) == [Ev::Ack])
        .await;
    assert_eq!(h.calls("codex").len(), 1);
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn replacement_stream_reuses_running_and_buffered_positions_without_stealing_handles() {
    let h = harness();
    let gate = h.calls.join("go");
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("go.started"));
    let release = hgl_ai_test_hub::signal::Gate::new(&gate);
    h.script("codex", &format!(
        "if [ \"$n\" = 1 ]; then echo ready > '{0}.started'; read -r token < '{0}'; fi\ncat '{1}'",
        gate.display(), fixture("codex-ok.jsonl")
    ));
    let (tx, j) = h.start(&["w1"]);
    let deliver = |stream, seq, issue| {
        h.bus.deliver_in_stream(
            "w1",
            stream,
            seq,
            1,
            note(Kind::Assign, "w1", issue, "work"),
        );
    };
    deliver(10, 4, 11);
    assert_eq!(started.next().await, "ready");
    deliver(10, 5, 12);
    deliver(20, 4, 13);
    deliver(20, 5, 14);
    h.bus
        .deliver_in_stream("w1", 20, 6, 1, note(Kind::Note, "w1", 14, "queued"));
    h.bus
        .until("all deliveries seen", || h.bus.admitted(6))
        .await;
    release.release();
    h.bus
        .until("both generations settled", || {
            h.bus.events(4).len() == 2 && h.bus.events(5).len() == 2
        })
        .await;
    assert_eq!(h.calls("codex").len(), 4);
    for (issue, stream, seq) in [(11, 10, 4), (12, 10, 5), (13, 20, 4), (14, 20, 5)] {
        let tree = h.bus.trees()[&format!("build-1.w1.demo-{issue}")].clone();
        assert_eq!(tree.notes_stream, Some(stream));
        assert_eq!(
            h.bus.completed_assignment(&seat("w1"), &tree.task),
            Some(seq)
        );
    }
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn other_stream_followup_waits_for_the_checkout_creator() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus
        .deliver_in_stream("w1", 10, 4, 1, note(Kind::Note, "w1", 11, "followup"));
    h.bus
        .deliver_in_stream("w1", 20, 1, 1, note(Kind::Assign, "w1", 11, "creator"));
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("creator and followup acknowledged", || {
            h.bus.events(1) == [Ev::Ack] && h.bus.events(4) == [Ev::Ack]
        })
        .await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 2);
    assert!(calls[0].stdin.contains("creator"));
    assert!(calls[1].stdin.contains("followup"));
    assert_eq!(calls[0].cwd, calls[1].cwd);
    assert_eq!(h.bus.trees()["build-1.w1.demo-11"].notes_stream, Some(20));
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn sendback_does_not_rebind_an_old_completion_locally_or_on_handover() {
    use hgl_ai_bridge::bus::TaskBus;
    for moved in [true, false] {
        let h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let assign = note(Kind::Assign, "w1", 11, "original");
        let task = assign.task().unwrap();
        h.bus.deliver_in_stream("w1", 10, 40, 1, assign);
        h.bus
            .until("original assignment", || h.bus.events(40) == [Ev::Ack])
            .await;
        h.bus
            .deliver_in_stream("w1", 20, 1, 1, note(Kind::Sendback, "w1", 11, "reuse"));
        h.bus
            .until("newer sendback", || h.bus.events(1) == [Ev::Ack])
            .await;
        stop_after_fetch(tx, j).await;
        let tree = &h.bus.trees()["build-1.w1.demo-11"];
        assert_eq!((tree.notes_stream, tree.handoff_seq), (Some(20), Some(1)));
        assert_eq!(
            (tree.assign_done_stream, tree.assign_done_seq),
            (Some(10), Some(40))
        );
        let file = hgl_ai_tree::read_task(&h.work().join("w1/demo-11")).unwrap();
        assert_eq!(
            (file.assign_done_stream, file.assign_done_seq),
            (Some(10), Some(40))
        );
        assert_eq!(file.effective_seq(), Some(1));
        assert_eq!(h.bus.completed_assignment(&seat("w1"), &task), Some(1));
        h.bus.ended_put(&seat("w1"), &task, 10).await.unwrap();
        let (tx, j) = if moved {
            h.start_with(&h.other_host("build-2"), &["w1"])
        } else {
            h.start(&["w1"])
        };
        h.bus.deliver_in_stream(
            "w1",
            20,
            40,
            1,
            note(Kind::Assign, "w1", 11, "fresh assignment"),
        );
        h.bus
            .until("new assignment", || h.bus.events(40) == [Ev::Ack, Ev::Ack])
            .await;
        assert_eq!(h.calls("codex").len(), 3, "moved={moved}");
        assert!(h.calls("codex")[2].stdin.contains("fresh assignment"));
        assert_eq!(h.bus.completed_assignment(&seat("w1"), &task), Some(40));
        let key = if moved {
            "build-2.w1.demo-11"
        } else {
            "build-1.w1.demo-11"
        };
        assert_eq!(h.bus.trees()[key].assign_done_stream, Some(20));
        stop_after_fetch(tx, j).await;
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn successor_binds_matching_registry_completion_before_ack() {
    use hgl_ai_tree::Registry;
    let h = harness();
    let note = note(Kind::Assign, "w1", 11, "handover");
    let tree: hgl_ai_proto::TreeRecord = serde_json::from_value(serde_json::json!({
        "host":"prior", "seat":"w1", "task":note.task(), "path":"unused",
        "created_at":"20260401T080000Z", "seq":4, "assign_done_seq":4, "assign_done_stream":10, "notes_stream":10
    }))
    .unwrap();
    h.bus.tree_put(&tree).await.unwrap();
    h.bus.deliver_in_stream("w1", 10, 4, 2, note);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("successor settled", || h.bus.events(4) == [Ev::Ack])
        .await;
    assert_eq!(h.bus.completed_assignment(&seat("w1"), &tree.task), Some(4));
    assert!(h.calls("codex").is_empty());
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn deferred_completion_keeps_its_handle_until_shared_evidence_survives() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.ended_down(false, true);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .deliver_in_stream("w1", 10, 4, 1, note(Kind::Assign, "w1", 11, "first"));
    h.bus
        .until("tree completion", || {
            h.bus
                .trees()
                .get("build-1.w1.demo-11")
                .is_some_and(|t| t.assign_done_seq == Some(4))
        })
        .await;
    h.bus
        .deliver_in_stream("w1", 20, 4, 1, note(Kind::Assign, "w1", 12, "second"));
    h.bus
        .until("replacement completion", || {
            h.bus
                .trees()
                .get("build-1.w1.demo-12")
                .is_some_and(|t| t.assign_done_seq == Some(4))
        })
        .await;
    assert!(h.bus.events(4).is_empty());
    h.bus.ended_down(false, false);
    h.bus
        .until("both repairs confirmed", || {
            h.bus.events(4) == [Ev::Ack, Ev::Ack]
        })
        .await;
    for issue in [11, 12] {
        assert_eq!(
            h.bus.completed_assignment(
                &seat("w1"),
                &TaskKey {
                    repo: "demo".into(),
                    issue
                }
            ),
            Some(4)
        );
    }
    assert_eq!(h.calls("codex").len(), 2);
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn grouped_notes_keep_stream_order_after_late_delivery() {
    let h = harness();
    let gate = h.calls.join("go");
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("go.started"));
    let release = hgl_ai_test_hub::signal::Gate::new(&gate);
    h.script(
        "codex",
        &format!(
            "case \"$(pwd)\" in *demo-11*) echo ready > '{0}.started'; read -r token < '{0}';; esac\ncat '{1}'",
            gate.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    assert_eq!(started.next().await, "ready");
    let older = note(Kind::Assign, "w1", 12, "older-marker");
    let a = h.bus.push("nobody", older.clone());
    let b = h
        .bus
        .push("w1", note(Kind::Question, "w1", 12, "newer-marker"));
    h.bus.until("newer queued", || h.bus.admitted(b)).await;
    h.bus.redeliver("w1", a, older);
    h.bus.until("older queued", || h.bus.admitted(a)).await;
    release.release();
    h.bus
        .until("both acked", || {
            h.bus.events(busy) == [Ev::Ack]
                && h.bus.events(a) == [Ev::Ack]
                && h.bus.events(b) == [Ev::Ack]
        })
        .await;
    let calls = h.calls("codex");
    assert!(
        calls[1].stdin.find("older-marker").unwrap() < calls[1].stdin.find("newer-marker").unwrap()
    );
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn startup_drains_all_batches_before_selecting_or_starting_closed_tasks() {
    let mut h = harness();
    h.opts.fetch_max = 2;
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("go.started"));
    let release = hgl_ai_test_hub::signal::Gate::new(&h.calls.join("go"));
    h.script(
        "claude",
        &format!(
            "echo ready > '{0}.started'; read -r token < '{0}'\ncat '{1}'",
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
    h.bus
        .until("closed processed before starting", || {
            h.bus.events(closed) == [Ev::Ack]
        })
        .await;
    assert_eq!(started.next().await, "ready");
    assert!(h.calls("claude")[0].cwd.contains("demo-99-review"));
    assert_eq!(h.bus.events(moot_seq), [Ev::Ack]);
    assert!(!h.work().join("r1/demo-88-review").exists());
    assert!(h.bus.events(high_seq).is_empty());
    release.release();
    h.bus
        .until("priority acked", || h.bus.events(high_seq) == [Ev::Ack])
        .await;
    stop_after_fetch(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn unauthorized_high_priority_does_not_reorder_a_seat() {
    let h = harness();
    let gate = h.calls.join("go");
    let started = hgl_ai_test_hub::signal::Signal::new(&h.calls.join("go.started"));
    let release = hgl_ai_test_hub::signal::Gate::new(&gate);
    h.script(
        "codex",
        &format!(
            "case \"$(pwd)\" in *demo-11*) echo ready > '{0}.started'; read -r token < '{0}';; esac\ncat '{1}'",
            gate.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let busy = h.bus.push("w1", note(Kind::Assign, "w1", 11, "busy"));
    assert_eq!(started.next().await, "ready");
    let normal = h.bus.push("w1", note(Kind::Assign, "w1", 12, "normal"));
    let mut forged = note(Kind::Assign, "w1", 13, "forged");
    forged.sender = seat("w1");
    forged.priority = hgl_ai_proto::NotePriority::High;
    let high = h.bus.push("w1", forged);
    h.bus
        .until("queued", || h.bus.admitted(normal) && h.bus.admitted(high))
        .await;
    release.release();
    h.bus
        .until("finished", || {
            h.bus.events(busy) == [Ev::Ack]
                && h.bus.events(normal) == [Ev::Ack]
                && h.bus.events(high) == [Ev::Ack]
        })
        .await;
    let calls = h.calls("codex");
    assert!(calls[1].cwd.contains("demo-12"));
    assert!(calls[2].cwd.contains("demo-13"));
    stop_after_fetch(tx, j).await;
}

/// Hold a real JetStream delivery inside a fetch until the test releases it.
#[cfg(feature = "integration-tests")]
struct GatedInbox {
    inner: hgl_ai_bus::Inbox,
    calls: usize,
    acquired: Arc<tokio::sync::Notify>,
    release: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[cfg(feature = "integration-tests")]
impl hgl_ai_bridge::InboxApi for GatedInbox {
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
            // Cancellation drops the receiver with this fetch. The test's
            // release then fails even if another pull immediately starts.
            let release = self.release.take().unwrap();
            self.acquired.notify_one();
            release.await.unwrap();
        }
        Ok(ds)
    }
}

#[cfg(feature = "integration-tests")]
pub(super) struct LiveHub {
    #[allow(dead_code)]
    inner: hgl_ai_test_hub::TestHub,
    pub(super) url: String,
    pub(super) token: String,
}

#[cfg(feature = "integration-tests")]
impl LiveHub {
    pub(super) fn pid(&self) -> u32 {
        self.inner.pid()
    }

    pub(super) fn start() -> Option<Self> {
        let token = format!("wake{}", std::process::id());
        let inner = hgl_ai_test_hub::HubOptions::flags()
            .auth_token(&token)
            .require(true)
            .try_start()?;
        let url = inner.url().to_string();
        Some(Self { inner, url, token })
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_control_close_bounds_delivery_processing_and_returns_held_notes() {
    let Some(hub) = LiveHub::start() else { return };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let mut h = harness();
    h.opts.nak_delay = Duration::ZERO;
    let seat = hgl_ai_bridge::testing::new_seat(h.cfg.seats[0].clone());
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let mut inbox = bus.inbox(seat.name()).await.unwrap();
    let buffered = 4 * hgl_ai_bridge::testing::DELIVERY_BATCH;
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
    let fetcher = tokio::spawn(hgl_ai_bridge::testing::fetch_inbox(
        seat.name().clone(),
        tx.clone(),
        sync_rx,
        stopped,
        inbox,
        (8, Duration::ZERO),
        watch::channel(true).1,
    ));
    let (control, state) = watch::channel(RunState::Serving);
    let serving = hgl_ai_bridge::testing::serve_inbox(
        bridge.clone(),
        &seat,
        state,
        rx,
        sync_tx,
        fetch_stop,
        fetcher,
    );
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
        processed <= hgl_ai_bridge::testing::DELIVERY_BATCH,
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

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_wakeup_does_not_cancel_a_fetch_holding_a_closed_note() {
    let Some(hub) = LiveHub::start() else { return };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = seat("r1");
    let inbox = bus.inbox(&seat).await.unwrap();
    let acquired = Arc::new(tokio::sync::Notify::new());
    let (release, held) = tokio::sync::oneshot::channel();
    let inbox = GatedInbox {
        inner: inbox,
        calls: 0,
        acquired: acquired.clone(),
        release: Some(held),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (sync_tx, sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stopped) = watch::channel(false);
    let mut review = note(Kind::Review, "r1", 7, "review");
    review.head = Some("a".repeat(40));
    bus.send(&review).await.unwrap();
    let fetch = hgl_ai_bridge::testing::fetch_inbox(
        seat.clone(),
        tx,
        sync_rx,
        stopped,
        inbox,
        (8, Duration::from_secs(30)),
        watch::channel(true).1,
    );
    tokio::pin!(fetch);
    let first = tokio::select! {
        _ = &mut fetch => panic!("fetcher stopped before the first delivery"),
        first = rx.recv() => first.unwrap().unwrap(),
    };
    assert_eq!(first.note.kind, Kind::Review);
    bus.send(&note(Kind::Closed, "r1", 7, "closed"))
        .await
        .unwrap();
    tokio::select! {
        _ = &mut fetch => panic!("fetcher stopped before the second delivery"),
        _ = acquired.notified() => {}
    }
    sync_tx.send(()).unwrap();
    // Drive the fetcher with sync ready while the second delivery is held.
    assert!(futures::poll!(&mut fetch).is_pending());
    assert!(
        matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "no catch-up marker while a fetch holds the ending"
    );
    release.send(()).expect("the held fetch was cancelled");
    let closed = tokio::select! {
        _ = &mut fetch => panic!("fetcher stopped before catch-up"),
        closed = async {
            let closed = rx.recv().await.unwrap().unwrap();
            assert!(rx.recv().await.unwrap().is_none());
            closed
        } => closed,
    };
    assert_eq!(closed.note.kind, Kind::Closed);
    first.ack().await.unwrap();
    closed.ack().await.unwrap();
    stop.send_replace(true);
    fetch.await;
}

#[cfg(feature = "integration-tests")]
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
    let (release, held) = tokio::sync::oneshot::channel();
    let inbox = GatedInbox {
        inner: inbox,
        calls: 0,
        acquired: acquired.clone(),
        release: Some(held),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (_sync_tx, sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop, stopped) = watch::channel(false);
    bus.send(&note(Kind::Note, "r1", 7, "first")).await.unwrap();
    let task = tokio::spawn(hgl_ai_bridge::testing::fetch_inbox(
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
    release.send(()).expect("the held fetch was cancelled");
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

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_shutdown_waits_for_inflight_fetch_and_hands_back_its_delivery() {
    let Some(hub) = LiveHub::start() else { return };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let seat = seat("r1");
    let inbox = bus.inbox(&seat).await.unwrap();
    let acquired = Arc::new(tokio::sync::Notify::new());
    let (release, held) = tokio::sync::oneshot::channel();
    let inbox = GatedInbox {
        inner: inbox,
        calls: 0,
        acquired: acquired.clone(),
        release: Some(held),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (_sync_tx, sync_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stopped) = watch::channel(false);
    bus.send(&note(Kind::Note, "r1", 7, "first")).await.unwrap();
    let fetch = hgl_ai_bridge::testing::fetch_inbox(
        seat.clone(),
        tx,
        sync_rx,
        stopped,
        inbox,
        (8, Duration::from_secs(30)),
        watch::channel(true).1,
    );
    tokio::pin!(fetch);
    let first = tokio::select! {
        _ = &mut fetch => panic!("fetcher stopped before the first delivery"),
        first = rx.recv() => first.unwrap().unwrap(),
    };
    first.ack().await.unwrap();
    bus.send(&note(Kind::Closed, "r1", 7, "closed"))
        .await
        .unwrap();
    tokio::select! {
        _ = &mut fetch => panic!("fetcher stopped before the second delivery"),
        _ = acquired.notified() => {}
    }
    stop.send_replace(true);
    assert!(futures::poll!(&mut fetch).is_pending());
    release.send(()).expect("the held fetch was cancelled");
    fetch.await;
    let closed = rx.try_recv().unwrap().unwrap();
    assert_eq!(closed.note.kind, Kind::Closed);
    closed.nak(Duration::ZERO).await.unwrap();
    let mut inbox = bus.inbox(&seat).await.unwrap();
    let again = inbox.fetch(1, Duration::from_secs(5)).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].note.kind, Kind::Closed);
    again[0].ack().await.unwrap();
}
