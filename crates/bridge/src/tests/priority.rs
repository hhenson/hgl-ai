//! Priority dispatch wakes promptly even when the inbox normally waits much longer.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_wakes_a_long_idle_fetch() {
    let mut h = harness();
    h.opts.fetch_wait = Duration::from_secs(20);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push("w1", note(Kind::Assign, "w1", 7, "work"));
    tokio::time::timeout(Duration::from_secs(3), async {
        while h.bus.events(seq) != [Ev::Ack] {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sync must interrupt the idle fetch");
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
