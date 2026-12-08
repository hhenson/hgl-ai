use super::*;

#[tokio::test(start_paused = true)]
async fn drain_holds_assign_until_the_gate_opens_and_tells_once_per_change() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.set_state("mode", "drain");
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 1, "[claude] Assign: demo#1 One"),
    );
    let b = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 2, "[claude] Assign: demo#2 Two"),
    );
    paused_until("both kept alive", || {
        h.bus.progressed(a) && h.bus.progressed(b)
    })
    .await;
    settle(Duration::from_millis(500)).await;
    assert!(
        h.bus.events(a).is_empty() && h.bus.events(b).is_empty(),
        "held, neither naked (max_deliver) nor acked: {:?} {:?}",
        h.bus.events(a),
        h.bus.events(b)
    );
    assert_eq!(h.bus.sent_containing("mode is drain").len(), 1);
    assert!(h.calls("codex").is_empty());
    assert!(!h.work().join("w1/demo-1").exists());
    h.bus.set_state("mode", "normal");
    paused_until("both run once the gate opens", || {
        h.bus.events(a) == [Ev::Ack] && h.bus.events(b) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 2);
    paused_until("open again", || {
        h.bus.sent_containing("taking new work again").len() == 1
    })
    .await;
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn low_disk_holds_assign_and_shutdown_hands_it_back() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.disk.0.store(hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 1, "[claude] Assign: demo#1 One"),
    );
    paused_until("kept alive", || h.bus.progressed(a)).await;
    settle(Duration::from_millis(300)).await;
    assert!(h.bus.events(a).is_empty(), "{:?}", h.bus.events(a));
    let told = h.bus.sent_containing("below min_free_gb 200");
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].sender.as_str(), "build-1");
    assert!(h.calls("codex").is_empty());
    // A stopping bridge hands the held note back for redelivery.
    stop_paused(tx, j).await;
    assert_eq!(h.bus.events(a), [Ev::Nak(Duration::from_millis(50))]);
    // Space again: the next bridge runs it.
    h.disk
        .0
        .store(1000 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    let (tx, j) = h.start(&["w1"]);
    paused_until("run after the redelivery", || {
        h.bus.events(a) == [Ev::Nak(Duration::from_millis(50)), Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);
    stop_paused(tx, j).await;
}

/// A note of a task queued behind its `assign` joins the assign's turn in the new tree
/// rather than running in the inbox; under low disk, a review (a new tree) waits too.
#[tokio::test(start_paused = true)]
async fn follow_ups_join_their_tasks_tree_and_low_disk_holds_every_new_tree() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    h.bus.set_state("mode", "drain");
    let (tx, j) = h.start(&["w1", "r1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 9, "[claude] Assign: demo#9 Nine"),
    );
    let q = h.bus.push(
        "w1",
        note(
            Kind::Answer,
            "w1",
            9,
            "[claude] Answer: use the second form",
        ),
    );
    paused_until("both held", || h.bus.progressed(a) && h.bus.progressed(q)).await;
    settle(Duration::from_millis(300)).await;
    assert!(
        h.calls("codex").is_empty(),
        "the answer waits with its assign"
    );
    h.bus.set_state("mode", "normal");
    paused_until("one turn for both", || {
        h.bus.events(a) == [Ev::Ack] && h.bus.events(q) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].cwd,
        h.work().join("w1/demo-9/src").display().to_string()
    );
    assert!(
        calls[0].stdin.contains("Note 2 of 2: answer"),
        "{}",
        calls[0].stdin
    );

    h.disk.0.store(hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let mut rv = note(Kind::Review, "r1", 10, "[claude] Review: demo#10");
    rv.head = Some(head);
    let r = h.bus.push("r1", rv);
    paused_until("the review held", || h.bus.progressed(r)).await;
    assert!(h.calls("claude").is_empty());
    assert!(!h.work().join("r1/demo-10-review").exists());
    h.disk
        .0
        .store(1000 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    paused_until("reviewed once there is room", || {
        h.bus.events(r) == [Ev::Ack]
    })
    .await;
    stop_paused(tx, j).await;
}

/// The bot's P2: under `drain` and low disk at once, low disk rules: a review, which drain
/// lets through, makes no tree on the full disk.
#[tokio::test(start_paused = true)]
async fn low_disk_holds_new_trees_under_drain_too() {
    let h = harness();
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    h.bus.set_state("mode", "drain");
    h.disk.0.store(hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    let (tx, j) = h.start(&["r1"]);
    let mut rv = note(Kind::Review, "r1", 62, "[claude] Review: demo#62");
    rv.head = Some(
        h.git
            .run(&h.seed, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string(),
    );
    let r = h.bus.push("r1", rv);
    paused_until("the review held", || h.bus.progressed(r)).await;
    settle(Duration::from_millis(300)).await;
    assert!(h.calls("claude").is_empty());
    assert!(!h.work().join("r1/demo-62-review").exists());
    assert_eq!(h.bus.sent_containing("below min_free_gb").len(), 1);
    assert!(h.bus.sent_containing("mode is drain").is_empty());
    // Room again, still draining: the review is in-flight work and runs.
    h.disk
        .0
        .store(1000 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    paused_until("reviewed under drain", || h.bus.events(r) == [Ev::Ack]).await;
    stop_paused(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_review_waits_for_disk_before_removing_old_tree() {
    let h = harness();
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let (tx, j) = h.start(&["r1"]);
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let mut review = note(Kind::Review, "r1", 982, "[claude] Review: demo#982");
    review.head = Some(head);
    let first = h.bus.push("r1", review.clone());
    eventually("first review", || h.bus.events(first) == [Ev::Ack]).await;
    let marker = h.work().join("r1/demo-982-review/src/kept-marker");
    std::fs::write(&marker, "keep").unwrap();
    h.disk.0.store(hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    let second = h.bus.push("r1", review);
    eventually("replacement held", || h.bus.progressed(second)).await;
    assert!(marker.exists());
    assert_eq!(h.calls("claude").len(), 1);
    h.disk
        .0
        .store(1000 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    eventually("replacement runs", || h.bus.events(second) == [Ev::Ack]).await;
    assert_eq!(h.calls("claude").len(), 2);
    assert!(!marker.exists());
    stop(tx, j).await;
}

/// Every entry under `p`, and `p`, last modified `age` ago (symlinks not followed).
fn age_tree(p: &std::path::Path, age: Duration) {
    let t = std::time::SystemTime::now() - age;
    let mut stack = vec![p.to_path_buf()];
    let mut all = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let m = std::fs::symlink_metadata(e.path()).unwrap();
            if m.is_symlink() {
                continue;
            }
            if m.is_dir() {
                stack.push(e.path());
            }
            all.push(e.path());
        }
    }
    for e in all.iter().rev() {
        let f = if e.is_dir() {
            std::fs::File::open(e)
        } else {
            std::fs::File::options().write(true).open(e)
        };
        if let Ok(f) = f {
            let _ = f.set_modified(t);
        }
    }
}

/// hgl-ai#538 (PROTO-27): the daily report lists an idle task tree's build output over the
/// budget as `would remove`, removes nothing, and lists a directory without task.json as
/// unowned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_daily_report_lists_idle_build_output_and_removes_nothing() {
    let mut h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 1, "[claude] Assign: demo#1 One"),
    );
    eventually("the tree made", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let tree = h.work().join("w1/demo-1");
    std::fs::create_dir_all(tree.join("build/target")).unwrap();
    std::fs::write(tree.join("build/target/blob"), vec![0u8; 5000]).unwrap();
    let orphan = h.work().join("w1/demo-2");
    std::fs::create_dir_all(orphan.join("build")).unwrap();
    std::fs::write(orphan.join("build/blob"), vec![0u8; 5000]).unwrap();
    for p in [&tree, &orphan] {
        age_tree(p, Duration::from_secs(3 * 86_400 + 3600));
    }
    h.cfg.limits.target_budget_gb = 0;
    hgl_ai_bridge::testing::report(h.bridge(&h.cfg, h.bus.clone()).as_ref()).await;
    let r = h
        .bus
        .sent_containing("Reclaim of build output over 0 GB (dry run):");
    assert_eq!(r.len(), 1);
    let body = &r[0].body;
    assert!(
        body.contains("would remove demo#1 w1/demo-1/build 5000 idle 3d, over the budget\n"),
        "{body}"
    );
    assert!(
        body.contains("skip w1/demo-2 unowned: no readable task.json\n"),
        "{body}"
    );
    assert!(
        body.contains("totals: would remove 1 directories, 5000 bytes; 1 skipped\n"),
        "{body}"
    );
    assert!(tree.join("build/target/blob").exists() && orphan.join("build/blob").exists());
    // Off: no pass.
    h.cfg.limits.reclaim = hgl_ai_config::Reclaim::Off;
    hgl_ai_bridge::testing::report(h.bridge(&h.cfg, h.bus.clone()).as_ref()).await;
    assert_eq!(
        h.bus
            .sent_containing("Reclaim of build output over 0 GB")
            .len(),
        1
    );
}

/// Beat until `f` holds: the alert is measured and sent off the beat.
async fn beat_until<B: hgl_ai_bridge::BusApi>(
    bridge: &Arc<Bridge<B>>,
    what: &str,
    f: impl Fn() -> bool,
) {
    // Counted in beats, each one's pass finished: no clock (review on #566, seq 8435).
    for _ in 0..20 {
        if f() {
            return;
        }
        beat(bridge).await;
    }
    assert!(f(), "not after 20 beats: {what}");
}

/// One beat, its alert pass (measure, record, send, mark) finished when this returns.
async fn beat<B: hgl_ai_bridge::BusApi>(bridge: &Arc<Bridge<B>>) {
    if let Some(pass) = hgl_ai_bridge::testing::disk_watch(bridge) {
        pass.await.unwrap();
    }
}

/// Beat `n` times, each pass finished before the next.
async fn beats<B: hgl_ai_bridge::BusApi>(bridge: &Arc<Bridge<B>>, n: usize) {
    for _ in 0..n {
        beat(bridge).await;
    }
}

/// hgl-ai#538: the controller hears of each threshold, with the largest directories;
/// below `min_free_gb` again every `disk_alert_every`; then that it cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn low_disk_alerts_the_controller_at_each_threshold() {
    let mut h = harness();
    h.opts.disk_alert_every = Duration::from_secs(3600);
    std::fs::create_dir_all(h.work().join("calibration")).unwrap();
    std::fs::write(h.work().join("calibration/out"), vec![0u8; 5000]).unwrap();
    std::fs::create_dir_all(h.work().join("w1/demo-7/build")).unwrap();
    std::fs::write(h.work().join("w1/demo-7/build/out"), vec![0u8; 5000]).unwrap();
    h.cfg.limits.target_budget_gb = 0;
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let alerts = |what: &str| h.bus.sent_containing(&format!("build-1: disk {what}"));
    beats(&bridge, 2).await;
    assert!(
        h.bus.sent_containing("build-1: disk").is_empty(),
        "room: nothing"
    );
    h.disk
        .0
        .store(399 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    beat_until(&bridge, "low", || alerts("low").len() == 1).await;
    let low = &alerts("low")[0];
    assert_eq!(low.recipient, h.cfg.controller().unwrap());
    assert!(
        low.body.starts_with("[bridge] build-1: disk low, 399 GB free under work_root, under twice min_free_gb 200. Largest under work_root: calibration 5 kB"),
        "{}",
        low.body
    );
    assert!(
        low.body.contains("Build output over 0 GB: w1/demo-7 5 kB."),
        "{}",
        low.body
    );
    beats(&bridge, 3).await;
    h.disk
        .0
        .store(150 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    beat_until(&bridge, "critical", || alerts("critical").len() == 1).await;
    assert!(
        alerts("critical")[0]
            .body
            .contains("under min_free_gb 200: no new tree until it clears")
    );
    beats(&bridge, 3).await;
    assert_eq!((alerts("low").len(), alerts("critical").len()), (1, 1));
    // Better, still low: a change, told (rule 11).
    h.disk
        .0
        .store(250 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    beat_until(&bridge, "eased", || alerts("low").len() == 2).await;
    h.disk
        .0
        .store(1000 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    beat_until(&bridge, "clear", || alerts("clear").len() == 1).await;
    beats(&bridge, 3).await;
    assert_eq!(alerts("clear").len(), 1);

    // Repeated while critical, at the configured interval.
    h.opts.disk_alert_every = Duration::ZERO;
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    h.disk.0.store(hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    beat_until(&bridge, "again", || alerts("critical").len() == 3).await;
}

/// Review 6122762587: a failed send keeps the alert pending and sends it at a later beat;
/// a restart neither loses nor repeats it (a resend is the same message).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_alert_survives_a_failed_send_and_a_restart() {
    let h = harness();
    let alerts = || h.bus.sent_containing("build-1: disk critical");
    h.disk
        .0
        .store(150 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    h.bus.fail_sends(Kind::Note, 2);
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    beats(&bridge, 1).await;
    assert!(alerts().is_empty(), "the hub did not take it");
    let state = h.root.join("data/bridge/disk-alert.json");
    assert!(
        std::fs::read_to_string(&state)
            .unwrap()
            .contains("disk critical"),
        "recorded"
    );
    beat_until(&bridge, "sent once the hub answers", || alerts().len() == 1).await;
    let first = alerts()[0].clone();
    // A new bridge within the hour: delivered already, nothing again.
    let restarted = h.bridge(&h.cfg, h.bus.clone());
    beats(&restarted, 3).await;
    assert_eq!(alerts().len(), 1);
    // A stop after the send, before it was marked: the restart sends the same message.
    let mut st: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    st["pending"] = serde_json::json!({"level": "critical", "note": first});
    std::fs::write(&state, st.to_string()).unwrap();
    // Other data now (review on #566, seq 8671): a note made again from it, even in the same
    // second, differs from the one recorded; only a replay of the record matches.
    h.disk
        .0
        .store(149 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    let restarted = h.bridge(&h.cfg, h.bus.clone());
    beat_until(&restarted, "resent", || alerts().len() == 2).await;
    beats(&restarted, 3).await;
    let sent = alerts();
    assert_eq!(sent.len(), 2, "only the pending one");
    assert_eq!(sent[1].body, first.body, "the recorded note, replayed");
    assert!(sent[1].body.contains("150 GB free"), "{}", sent[1].body);
    assert_eq!(sent[1].msg_id(), sent[0].msg_id(), "the hub drops the copy");
}

/// Review 6122762587: no reading of free space is no alert, not a critical one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unread_disk_is_not_an_alert() {
    let h = harness();
    h.disk.0.store(u64::MAX, Ordering::SeqCst);
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    beats(&bridge, 3).await;
    assert!(h.bus.sent_containing("build-1: disk").is_empty());
}

/// Review 6123144403 (rule 12): the hub took the alert but its record could not be written;
/// the write is tried again at later beats, at the same level, so a restart within the
/// interval sends nothing again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_alert_record_write_is_retried() {
    let h = harness();
    let alerts = || h.bus.sent_containing("build-1: disk critical");
    let state = h.root.join("data/bridge/disk-alert.json");
    // The record's place taken: every write fails.
    std::fs::create_dir_all(state.join("blocker")).unwrap();
    h.disk
        .0
        .store(150 * hgl_ai_bridge::disk::GB, Ordering::SeqCst);
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    beat_until(&bridge, "sent though unrecorded", || alerts().len() == 1).await;
    beats(&bridge, 2).await;
    assert_eq!(alerts().len(), 1, "delivered, held in memory");
    // Storage back: a later beat at the same level writes it.
    std::fs::remove_dir_all(&state).unwrap();
    beat_until(&bridge, "written", || state.is_file()).await;
    let st: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    assert_eq!(st["delivered"], serde_json::json!("critical"), "{st}");
    let restarted = h.bridge(&h.cfg, h.bus.clone());
    beats(&restarted, 3).await;
    assert_eq!(alerts().len(), 1, "no second alert within the interval");
}
