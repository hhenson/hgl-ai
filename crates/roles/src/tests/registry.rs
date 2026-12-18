use super::*;

#[tokio::test(start_paused = true)]
async fn replay_repairs_shared_cursor_after_checkout_loss() {
    replay_after_cursor_failure(true).await;
}

#[tokio::test(start_paused = true)]
async fn replay_repairs_shared_cursor_with_both_tree_markers() {
    replay_after_cursor_failure(false).await;
}

async fn replay_after_cursor_failure(remove: bool) {
    use hgl_ai_bridge::bus::TaskBus;
    use hgl_ai_tree::Registry;

    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let assign = note(Kind::Assign, "w1", 987, "original");
    let task = assign.task().unwrap();
    let worker = &assign.recipient;
    let key = "build-1.w1.demo-987";
    h.bus.set_completion_cursor_down(true);
    h.bus.deliver_in_stream("w1", 10, 1, 1, assign.clone());
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("registered completion", || {
            h.bus
                .trees()
                .get(key)
                .is_some_and(|t| t.assign_done_seq == Some(1))
        })
        .await;
    stop_after_fetch(tx, j).await;
    assert!(!h.bus.events(1).contains(&Ev::Ack));
    let stamp = hgl_ai_bus::DeliveryStamp {
        stream_created: 10,
        seq: 1,
    };
    assert!(
        h.bus
            .completed_in_stream(worker, &task, stamp)
            .await
            .unwrap()
    );
    assert_eq!(h.bus.completed_assignment(worker, &task), None);
    let dir = h.work().join("w1/demo-987");
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(1)
    );
    if remove {
        let trees = Trees::new(&h.cfg, h.git.clone()).unwrap();
        trees.remove(worker, &task, false).unwrap().unwrap();
        h.bus.tree_del(key).await.unwrap();
        assert!(!dir.exists());
    }

    h.bus.deliver_in_stream("w1", 10, 1, 2, assign.clone());
    h.bus
        .deliver_in_stream("w1", 10, 2, 1, note(Kind::Closed, "w1", 988, "unrelated"));
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(2).await, [Ev::Ack]);
    assert!(!h.bus.events(1).contains(&Ev::Ack));
    h.bus.set_completion_cursor_down(false);
    h.bus
        .until("replay settled", || h.bus.events(1).contains(&Ev::Ack))
        .await;
    assert_eq!(h.bus.completed_assignment(worker, &task), Some(1));
    assert_eq!(h.calls("codex").len(), 1);
    assert_eq!(h.bus.trees().contains_key(key), !remove);
    stop_after_fetch(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn grouped_sendback_keeps_exact_assign_completion_during_registry_repair() {
    let h = harness();
    let (started, gate) = h.gate_first_turn();
    let key = "build-1.w1.demo-987";
    let assign = note(Kind::Assign, "w1", 987, "original");
    let task = assign.task().unwrap();
    h.bus.deliver_in_stream("w1", 10, 1, 1, assign.clone());
    h.bus
        .deliver_in_stream("w1", 10, 2, 1, note(Kind::Sendback, "w1", 987, "grouped"));
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(started.next().await, "ready");
    assert!(h.calls("codex")[0].stdin.contains("grouped"));
    let trees = Trees::new(&h.cfg, h.git.clone()).unwrap();
    let held = FileLock::registry(trees.layout().root(), key)
        .await
        .unwrap();
    gate.release();
    assert_eq!(h.bus.wait_settled(2).await, [Ev::Ack]);
    assert_eq!(h.bus.completed_assignment(&seat("w1"), &task), Some(2));
    assert!(h.bus.events(1).is_empty());
    stop_after_fetch(tx, j).await;
    drop(held);

    let dir = h.work().join("w1/demo-987");
    let file = hgl_ai_tree::read_task(&dir).unwrap();
    assert_eq!((file.assign_seq, file.handoff_seq), (Some(1), Some(2)));
    assert_eq!(file.assign_done_seq, None);
    assert_eq!(h.bus.trees()[key].assign_done_seq, None);
    h.bus.deliver_in_stream("w1", 10, 1, 2, assign);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("replayed assign settled", || {
            h.bus.events(1).contains(&Ev::Ack)
        })
        .await;
    stop_after_fetch(tx, j).await;
    assert_eq!(h.calls("codex").len(), 1);
    let file = hgl_ai_tree::read_task(&dir).unwrap();
    assert_eq!(
        (file.assign_done_stream, file.assign_done_seq),
        (Some(10), Some(1))
    );
    let rec = &h.bus.trees()[key];
    assert_eq!(
        (rec.assign_done_stream, rec.assign_done_seq),
        (Some(10), Some(1))
    );
    assert_eq!(h.bus.completed_assignment(&seat("w1"), &task), Some(2));
}

/// A Sendback completes on stream 10 at seq 40 and its tree goes. The
/// stream is replaced and a fresh Assign for the task arrives at seq 40.
/// Only a completion on its own stream may drop it.
#[tokio::test(start_paused = true)]
async fn a_completion_on_a_replaced_stream_does_not_drop_a_fresh_assign() {
    use hgl_ai_tree::Registry;

    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let assign = note(Kind::Assign, "w1", 990, "first");
    let task = assign.task().unwrap();
    let worker = &assign.recipient;
    let key = "build-1.w1.demo-990";
    h.bus.deliver_in_stream("w1", 10, 39, 1, assign.clone());
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(39).await, [Ev::Ack]);
    h.bus
        .deliver_in_stream("w1", 10, 40, 1, note(Kind::Sendback, "w1", 990, "second"));
    assert_eq!(h.bus.wait_settled(40).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert_eq!(h.calls("codex").len(), 2);
    assert_eq!(h.bus.completed_assignment(worker, &task), Some(40));
    let trees = Trees::new(&h.cfg, h.git.clone()).unwrap();
    trees.remove(worker, &task, false).unwrap().unwrap();
    h.bus.tree_del(key).await.unwrap();

    // Control: the completed Assign redelivered on its own stream drops.
    h.bus.deliver_in_stream("w1", 10, 39, 2, assign);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("redelivery dropped", || h.bus.events(39).len() == 2)
        .await;
    stop_after_fetch(tx, j).await;
    assert_eq!(h.bus.events(39), [Ev::Ack, Ev::Ack]);
    assert_eq!(h.calls("codex").len(), 2);

    h.bus
        .deliver_in_stream("w1", 20, 40, 1, note(Kind::Assign, "w1", 990, "fresh"));
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("fresh assign settled", || h.bus.events(40).len() == 2)
        .await;
    stop_after_fetch(tx, j).await;
    assert_eq!(h.bus.events(40), [Ev::Ack, Ev::Ack]);
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 3);
    assert!(calls[2].stdin.contains("fresh"));
}

#[tokio::test(start_paused = true)]
async fn a_legacy_completion_written_on_the_live_stream_drops_its_assign() {
    legacy_completion_on_stream_20(25, 0).await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_completion_written_before_the_stream_does_not_drop_its_assign() {
    legacy_completion_on_stream_20(15, 1).await;
}

/// An older bridge's marker without a stream counts only when written
/// after the delivery's stream was created, and that stream is live.
async fn legacy_completion_on_stream_20(written: i128, turns: usize) {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let assign = note(Kind::Assign, "w1", 991, "legacy");
    let task = assign.task().unwrap();
    h.bus
        .put_legacy_completion(&assign.recipient, &task, 40, written);
    h.bus.deliver_in_stream("w1", 20, 40, 1, assign);
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(40).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert_eq!(h.calls("codex").len(), turns);
}

/// A CLI that wins the shared lock can deregister the tree before
/// completion. The seat keeps serving and checks again under that lock.
#[tokio::test(start_paused = true)]
async fn assignment_completion_waits_for_cli_removal_without_restoring_its_record() {
    use hgl_ai_tree::Registry;
    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(200);
    let flag = h.root.join("release-clean");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done; cat '{}'",
            flag.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let task = TaskKey {
        repo: "demo".into(),
        issue: 987,
    };
    let key = "build-1.w1.demo-987";
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push("w1", note(Kind::Assign, "w1", 987, "Original"));
    paused_until("turn started", || !h.calls("codex").is_empty()).await;
    let trees = Trees::new(&h.cfg, h.git.clone()).unwrap();
    let held = FileLock::registry(trees.layout().root(), key)
        .await
        .unwrap();
    std::fs::write(flag, "").unwrap();
    paused_until("assignment finished", || {
        h.bus.completed_assignment(&seat("w1"), &task) == Some(seq)
    })
    .await;
    let other = h
        .bus
        .push("w1", note(Kind::Closed, "w1", 988, "Unrelated close"));
    paused_until("inbox served while CLI holds lock", || {
        h.bus.events(other) == [Ev::Ack]
    })
    .await;
    settle(h.opts.hub_retry * 2).await;
    assert_eq!(h.bus.trees()[key].assign_done_seq, None);
    assert!(h.bus.events(seq).is_empty());
    trees.remove(&seat("w1"), &task, false).unwrap().unwrap();
    h.bus.tree_del(key).await.unwrap();
    drop(held);
    paused_until("completion retired", || h.bus.events(seq) == [Ev::Ack]).await;
    assert!(!h.bus.trees().contains_key(key));
    stop_paused(tx, j).await;
}

/// hgl-ai#51: the report lists the trees, then a handoff turn registers a fresher record
/// before the report writes its listing. The report keeps the turn's `handoff_seq`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_listed_before_a_handoff_turn_keeps_the_turns_record() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 41, "[claude] Assign: demo#41 Rename it"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let key = "build-1.w1.demo-41";
    assert_eq!(h.bus.trees()[key].handoff_seq, Some(a));

    // The startup report has listed the tree (handoff `a`) and waits to write it.
    h.bus.hold_tree_merges();
    let reports = h.bus.sent_containing("work_root uses").len();
    let (tx, j) = h.start(&["w1"]);
    eventually("the report holds its listing", || {
        h.bus.tree_merges_held() == 1
    })
    .await;
    let back = h.bus.push(
        "w1",
        note(
            Kind::Sendback,
            "w1",
            41,
            "[claude] Sent back: demo#41 at 1f461fa7",
        ),
    );
    eventually("sendback acked", || h.bus.events(back) == [Ev::Ack]).await;
    assert_eq!(
        h.bus.trees()[key].handoff_seq,
        Some(back),
        "the turn's record"
    );

    h.bus.release_tree_merges();
    eventually("the report", || {
        h.bus.sent_containing("work_root uses").len() > reports
    })
    .await;
    let rec = &h.bus.trees()[key];
    assert_eq!(
        (rec.seq, rec.handoff_seq),
        (Some(a), Some(back)),
        "the report did not take the handoff back"
    );
    stop(tx, j).await;
}

/// r3 on #57: the report lists a tree, then `closed` removes it and an `assign` makes the
/// task's tree anew at that key. The report keeps the newer tree's record. (Its write of
/// demo#40, listed first, is held: a held write of demo#41 holds that key's removal, #58.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_listed_before_a_tree_was_made_anew_keeps_the_new_record() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    for (i, t) in [(40, "Move it"), (41, "Rename it")] {
        let a = h.bus.push(
            "w1",
            note(
                Kind::Assign,
                "w1",
                i,
                &format!("[claude] Assign: demo#{i} {t}"),
            ),
        );
        eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    }
    stop(tx, j).await;
    let key = "build-1.w1.demo-41";

    h.bus.hold_tree_merges();
    let reports = h.bus.sent_containing("work_root uses").len();
    let (tx, j) = h.start(&["w1"]);
    eventually("the report holds its write of demo#40", || {
        h.bus.tree_merges_held() == 1
    })
    .await;
    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 41, "[claude] Closed: demo#41"),
    );
    eventually("closed acked", || h.bus.events(c) == [Ev::Ack]).await;
    let again = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 41, "[claude] Assign: demo#41 Again"),
    );
    eventually("assign acked", || h.bus.events(again) == [Ev::Ack]).await;
    assert_eq!(h.bus.trees()[key].seq, Some(again), "the new tree's record");

    h.bus.release_tree_merges();
    eventually("the report", || {
        h.bus.sent_containing("work_root uses").len() > reports
    })
    .await;
    let rec = &h.bus.trees()[key];
    assert_eq!(
        (rec.seq, rec.handoff_seq),
        (Some(again), Some(again)),
        "the report did not bring the removed tree back"
    );
    stop(tx, j).await;
}

/// hgl-ai#58: the report has listed the tree and is writing it when `closed` removes the
/// tree. The removal's deregistering waits for that write, so no record is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_writing_a_tree_as_cleanup_removes_it_leaves_no_record() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 41, "[claude] Assign: demo#41 Rename it"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let key = "build-1.w1.demo-41";
    let dir = h.work().join("w1/demo-41");
    assert!(h.bus.trees().contains_key(key) && dir.exists());

    // The report is past its check that the tree is there, inside the write.
    h.bus.hold_tree_merges();
    let reports = h.bus.sent_containing("work_root uses").len();
    let (tx, j) = h.start(&["w1"]);
    eventually("the report holds its write", || {
        h.bus.tree_merges_held() == 1
    })
    .await;
    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 41, "[claude] Closed: demo#41"),
    );
    eventually("the tree removed", || !dir.exists()).await;

    h.bus.release_tree_merges();
    eventually("closed acked", || h.bus.events(c) == [Ev::Ack]).await;
    eventually("the report", || {
        h.bus.sent_containing("work_root uses").len() > reports
    })
    .await;
    assert!(
        !h.bus.trees().contains_key(key),
        "the report did not register the removed tree"
    );
    stop(tx, j).await;
}

/// A separate CLI removal waits for a report already inside its registry write.
#[tokio::test(start_paused = true)]
async fn cli_removal_waits_for_report_before_deregistering() {
    use hgl_ai_tree::Registry;

    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 41, "[claude] Assign: demo#41 Rename it"),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop_paused(tx, j).await;

    let key = "build-1.w1.demo-41";
    h.bus.hold_tree_merges();
    let (tx, j) = h.start(&["w1"]);
    paused_until("report holds its write", || h.bus.tree_merges_held() == 1).await;
    let mut cli_cfg = h.cfg.clone();
    cli_cfg.paths.data_dir = h.root.join("other-data").display().to_string();
    assert_ne!(cli_cfg.data_dir().unwrap(), h.cfg.data_dir().unwrap());
    let cli_trees = trees_of(&cli_cfg, h.git.clone());
    let root = cli_trees.layout().root().to_path_buf();
    let cli = tokio::spawn(async move { FileLock::registry(&root, key).await.unwrap() });
    // The report holds the real registry lock, so the CLI's patient retries cannot take
    // it however far the virtual clock runs.
    settle(Duration::from_millis(200)).await;
    assert!(
        !cli.is_finished(),
        "the CLI removal waits while the report holds the registry write"
    );
    h.bus.release_tree_merges();
    paused_until("the CLI took the registry lock", || cli.is_finished()).await;
    let held = cli.await.unwrap();
    let task = TaskKey {
        repo: "demo".into(),
        issue: 41,
    };
    cli_trees
        .remove(&seat("w1"), &task, false)
        .unwrap()
        .unwrap();
    h.bus.tree_del(key).await.unwrap();
    drop(held);
    assert!(!h.bus.trees().contains_key(key));
    stop_paused(tx, j).await;
}

/// A CLI holding the second tree's file lock removes it after the report lists it.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn report_checks_tree_after_taking_registry_file_lock() {
    use hgl_ai_tree::Registry;

    let h = harness();
    let trees = trees_of(&h.cfg, h.git.clone());
    for issue in [41, 42] {
        let task = TaskKey {
            repo: "demo".into(),
            issue,
        };
        trees
            .create(
                &seat("w1"),
                &task,
                &hgl_ai_tree::Create::Implement {
                    title: format!("Task {issue}"),
                    base: None,
                },
            )
            .unwrap();
    }
    let key = "build-1.w1.demo-42";
    let listed = trees.list().unwrap();
    let second = listed.iter().find(|t| t.record.key() == key).unwrap();
    h.bus.tree_merge(&second.record).await.unwrap();
    assert!(h.bus.trees().contains_key(key));
    let held = FileLock::registry(trees.layout().root(), key)
        .await
        .unwrap();
    let deps = Deps {
        closed: Arc::new(|_: &str, _: u64, _: bool| None),
        pr: Arc::new(hgl_ai_tree::stale::Unknown),
        title: h.title.clone(),
        pulls: Arc::new(hgl_ai_tree::stale::Unknown),
        ready: Arc::new(hgl_ai_tree::stale::Unknown),
    };
    let bridge = Arc::new(Bridge::new(
        h.cfg.clone(),
        h.bus.clone(),
        Service::new(trees, deps),
        h.disk.clone(),
        h.opts.clone(),
    ));
    let reporting = {
        let bridge = bridge.clone();
        tokio::spawn(async move { hgl_ai_bridge::testing::report(&bridge).await })
    };
    paused_until("report waits on the second tree's file lock", || {
        hgl_ai_bridge::testing::holds_registry_lock(&bridge, key)
    })
    .await;
    let task = TaskKey {
        repo: "demo".into(),
        issue: 42,
    };
    let trees = trees_of(&h.cfg, h.git.clone());
    trees.remove(&seat("w1"), &task, false).unwrap().unwrap();
    h.bus.tree_del(key).await.unwrap();
    drop(held);
    paused_until("the report finishes once the lock is released", || {
        reporting.is_finished()
    })
    .await;
    reporting.await.unwrap();
    assert!(h.bus.trees().contains_key("build-1.w1.demo-41"));
    assert!(
        !h.bus.trees().contains_key(key),
        "report recreated the removed tree's record"
    );
}

/// hgl-ai#58: the report lists two trees; while it writes the first, `closed` removes the
/// second. The report, checking before each write, does not register the second again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_does_not_register_a_tree_removed_after_its_listing() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    for (i, t) in [(41, "Rename it"), (42, "Move it")] {
        let a = h.bus.push(
            "w1",
            note(
                Kind::Assign,
                "w1",
                i,
                &format!("[claude] Assign: demo#{i} {t}"),
            ),
        );
        eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    }
    stop(tx, j).await;
    let (first, second) = ("build-1.w1.demo-41", "build-1.w1.demo-42");
    let dir = h.work().join("w1/demo-42");
    assert!(h.bus.trees().contains_key(second) && dir.exists());

    // The report holds its write of the first tree (they are listed in key order).
    h.bus.hold_tree_merges();
    let reports = h.bus.sent_containing("work_root uses").len();
    let (tx, j) = h.start(&["w1"]);
    eventually("the report holds its first write", || {
        h.bus.tree_merges_held() == 1
    })
    .await;
    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 42, "[claude] Closed: demo#42"),
    );
    eventually("the second tree removed", || !dir.exists()).await;

    h.bus.release_tree_merges();
    eventually("closed acked", || h.bus.events(c) == [Ev::Ack]).await;
    eventually("the report", || {
        h.bus.sent_containing("work_root uses").len() > reports
    })
    .await;
    let trees = h.bus.trees();
    assert!(
        trees.contains_key(first),
        "the first tree is still registered"
    );
    assert!(
        !trees.contains_key(second),
        "the report did not register the removed tree"
    );
    stop(tx, j).await;
}

/// The bot's P2: a removal on `landed` that fails (here the salvage patch cannot be written)
/// is not forgotten once the end is recorded: it is tried again until it works, and
/// reported then.
#[tokio::test(start_paused = true)]
async fn a_failed_removal_is_tried_again_until_it_works() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(200);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 61, "[claude] Assign: demo#61 Sixty-one"),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-61");
    std::fs::write(dir.join("src/wip.txt"), "unsaved\n").unwrap();
    // No salvage directory can be made: the patch cannot be written, so nothing is removed.
    let salvage = h.work().join("salvage");
    std::fs::write(&salvage, "not a directory").unwrap();
    let l = h.bus.push("w1", landed_for(&h, "w1", 61, false));
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert_eq!(h.bus.ended("w1", "demo", 61), Some(l), "the end stands");
    let told = h.bus.sent_containing("Cleanup: demo#61");
    assert_eq!(told.len(), 1);
    assert!(told[0].body.contains("tried again"), "{}", told[0].body);
    settle(Duration::from_millis(500)).await;
    assert!(dir.exists(), "still owed");
    assert!(h.bus.trees().contains_key("build-1.w1.demo-61"));
    // It can be written again: the next try removes the tree, salvages the work, says so.
    std::fs::remove_file(&salvage).unwrap();
    paused_until("removed on a later try", || !dir.exists()).await;
    paused_until("reported", || {
        !h.bus.sent_containing("removed demo-61 at try").is_empty()
    })
    .await;
    assert!(!h.bus.trees().contains_key("build-1.w1.demo-61"));
    let patches: Vec<_> = std::fs::read_dir(&salvage).unwrap().flatten().collect();
    assert_eq!(patches.len(), 1);
    stop_paused(tx, j).await;
    let owed = h.root.join("data/bridge/cleanup/w1.json");
    assert_eq!(std::fs::read_to_string(owed).unwrap().trim(), "[]");
}
