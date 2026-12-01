use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("both kept alive", || {
        h.bus.progressed(a) && h.bus.progressed(b)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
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
    eventually("both run once the gate opens", || {
        h.bus.events(a) == [Ev::Ack] && h.bus.events(b) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 2);
    eventually("open again", || {
        h.bus.sent_containing("taking new work again").len() == 1
    })
    .await;
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn low_disk_holds_assign_and_shutdown_hands_it_back() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.disk.0.store(crate::disk::GB, Ordering::SeqCst);
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 1, "[claude] Assign: demo#1 One"),
    );
    eventually("kept alive", || h.bus.progressed(a)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.bus.events(a).is_empty(), "{:?}", h.bus.events(a));
    let told = h.bus.sent_containing("below min_free_gb 200");
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].sender.as_str(), "build-1");
    assert!(h.calls("codex").is_empty());
    // A stopping bridge hands the held note back for redelivery.
    stop(tx, j).await;
    assert_eq!(h.bus.events(a), [Ev::Nak(Duration::from_millis(50))]);
    // Space again: the next bridge runs it.
    h.disk.0.store(1000 * crate::disk::GB, Ordering::SeqCst);
    let (tx, j) = h.start(&["w1"]);
    eventually("run after the redelivery", || {
        h.bus.events(a) == [Ev::Nak(Duration::from_millis(50)), Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);
    stop(tx, j).await;
}

/// A note of a task queued behind its `assign` joins the assign's turn in the new tree
/// rather than running in the inbox; under low disk, a review (a new tree) waits too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("both held", || h.bus.progressed(a) && h.bus.progressed(q)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        h.calls("codex").is_empty(),
        "the answer waits with its assign"
    );
    h.bus.set_state("mode", "normal");
    eventually("one turn for both", || {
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

    h.disk.0.store(crate::disk::GB, Ordering::SeqCst);
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let mut rv = note(Kind::Review, "r1", 10, "[claude] Review: demo#10");
    rv.head = Some(head);
    let r = h.bus.push("r1", rv);
    eventually("the review held", || h.bus.progressed(r)).await;
    assert!(h.calls("claude").is_empty());
    assert!(!h.work().join("r1/demo-10-review").exists());
    h.disk.0.store(1000 * crate::disk::GB, Ordering::SeqCst);
    eventually("reviewed once there is room", || {
        h.bus.events(r) == [Ev::Ack]
    })
    .await;
    stop(tx, j).await;
}

/// The bot's P2: under `drain` and low disk at once, low disk rules: a review, which drain
/// lets through, makes no tree on the full disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn low_disk_holds_new_trees_under_drain_too() {
    let h = harness();
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    h.bus.set_state("mode", "drain");
    h.disk.0.store(crate::disk::GB, Ordering::SeqCst);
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
    eventually("the review held", || h.bus.progressed(r)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.calls("claude").is_empty());
    assert!(!h.work().join("r1/demo-62-review").exists());
    assert_eq!(h.bus.sent_containing("below min_free_gb").len(), 1);
    assert!(h.bus.sent_containing("mode is drain").is_empty());
    // Room again, still draining: the review is in-flight work and runs.
    h.disk.0.store(1000 * crate::disk::GB, Ordering::SeqCst);
    eventually("reviewed under drain", || h.bus.events(r) == [Ev::Ack]).await;
    stop(tx, j).await;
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
    h.disk.0.store(crate::disk::GB, Ordering::SeqCst);
    let second = h.bus.push("r1", review);
    eventually("replacement held", || h.bus.progressed(second)).await;
    assert!(marker.exists());
    assert_eq!(h.calls("claude").len(), 1);
    h.disk.0.store(1000 * crate::disk::GB, Ordering::SeqCst);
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
    h.bridge(&h.cfg, h.bus.clone()).report(None).await;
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
    h.bridge(&h.cfg, h.bus.clone()).report(None).await;
    assert_eq!(
        h.bus
            .sent_containing("Reclaim of build output over 0 GB")
            .len(),
        1
    );
}
