use super::*;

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
    h.bus.wait_until(|| !h.bus.trees().contains_key(key)).await;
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

/// hgl-ai#1887: when the report holds a tree's in-process registry mutex behind its shared
/// file lock, a same-tree `closed` removes the directory locally and defers deregistration
/// without blocking the seat loop from serving unrelated deliveries.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn same_tree_closed_defers_deregistration_while_report_holds_registry_lock() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(200);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 42, "[claude] Assign: demo#42 Idle"),
    );
    h.bus.wait_until(|| h.bus.events(a) == [Ev::Ack]).await;
    h.bus
        .wait_until(|| !h.bus.sent_containing("work_root uses").is_empty())
        .await;

    let key = "build-1.w1.demo-42";
    let dir = h.work().join("w1/demo-42");
    assert!(dir.exists() && h.bus.trees().contains_key(key));

    let trees = trees_of(&h.cfg, h.git.clone());
    let held = FileLock::registry(trees.layout().root(), key)
        .await
        .unwrap();
    let reporting = {
        let bridge = bridge.clone();
        tokio::spawn(async move { hgl_ai_bridge::testing::report(&bridge).await })
    };
    hgl_ai_bridge::testing::wait_registry_lock(&bridge, key).await;

    let retries_before = hgl_ai_bridge::testing::cleanup_retries(&bridge);
    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 42, "[claude] Closed: demo#42"),
    );
    h.bus.wait_until(|| h.bus.events(c) == [Ev::Ack]).await;
    assert!(!dir.exists(), "local tree removed before ack");
    assert!(
        h.bus.trees().contains_key(key),
        "deregistration waits while the registry mutex is held"
    );
    let receipt = h
        .bus
        .sent_containing("Cleanup: demo#42")
        .pop()
        .expect("cleanup receipt");
    assert!(
        receipt.body.contains("registry deregistration deferred")
            && receipt.body.contains("retried when the lock releases"),
        "{}",
        receipt.body
    );

    let other = h
        .bus
        .push("w1", note(Kind::Closed, "w1", 988, "Unrelated close"));
    h.bus.wait_until(|| h.bus.events(other) == [Ev::Ack]).await;
    hgl_ai_bridge::testing::wait_cleanup_retries(&bridge, retries_before + 2).await;
    let dereg_path = h.root.join("data/bridge/cleanup/w1.deregister.json");
    let dereg_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dereg_path).unwrap()).unwrap();
    assert!(
        dereg_json[0]["tries"].as_u64().is_some_and(|t| t >= 2),
        "cleanup retry must actually run while lock is held: {dereg_json}"
    );
    let other2 = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 989, "Second unrelated close"),
    );
    h.bus.wait_until(|| h.bus.events(other2) == [Ev::Ack]).await;

    drop(held);
    reporting.await.unwrap();
    h.bus
        .wait_until(|| {
            !h.bus.trees().contains_key(key)
                && !h
                    .bus
                    .sent_containing(
                        "settled deregistration of removed generation for build-1.w1.demo-42",
                    )
                    .is_empty()
        })
        .await;

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    let owed = h.root.join("data/bridge/cleanup/w1.json");
    assert!(!owed.exists(), "no local removal was ever owed");
    assert_eq!(std::fs::read_to_string(dereg_path).unwrap().trim(), "[]");
}

/// hgl-ai#1887: the owed-cleanup retry path also defers deregistration when the registry
/// mutex is busy, serves unrelated deliveries, and preserves a newer generation on retry.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn owed_cleanup_defers_deregistration_and_preserves_newer_generation() {
    use hgl_ai_tree::Registry;

    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(200);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 43, "[claude] Assign: demo#43 Owed"),
    );
    h.bus.wait_until(|| h.bus.events(a) == [Ev::Ack]).await;
    h.bus
        .wait_until(|| !h.bus.sent_containing("work_root uses").is_empty())
        .await;

    let key = "build-1.w1.demo-43";
    let dir = h.work().join("w1/demo-43");
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 43, "[claude] Closed: demo#43"),
    );
    h.bus.wait_until(|| h.bus.events(c) == [Ev::Ack]).await;
    assert!(dir.exists());

    let trees = trees_of(&h.cfg, h.git.clone());
    let held = FileLock::registry(trees.layout().root(), key)
        .await
        .unwrap();
    let reporting = {
        let bridge = bridge.clone();
        tokio::spawn(async move { hgl_ai_bridge::testing::report(&bridge).await })
    };
    hgl_ai_bridge::testing::wait_registry_lock(&bridge, key).await;

    let retries_before = hgl_ai_bridge::testing::cleanup_retries(&bridge);
    std::fs::remove_dir_all(&obstruction).unwrap();
    hgl_ai_bridge::testing::wait_cleanup_retries(&bridge, retries_before + 1).await;
    assert!(!dir.exists(), "owed cleanup removes tree locally");
    assert!(h.bus.trees().contains_key(key));

    let other = h
        .bus
        .push("w1", note(Kind::Closed, "w1", 990, "Unrelated close"));
    h.bus.wait_until(|| h.bus.events(other) == [Ev::Ack]).await;

    // Register a newer generation at the same key before releasing the lock.
    let mut newer = h.bus.trees()[key].clone();
    newer.created_at = "2099-01-01T00:00:00Z".into();
    newer.seq = Some(c + 10);
    h.bus.tree_put(&newer).await.unwrap();

    drop(held);
    reporting.await.unwrap();
    h.bus
        .wait_until(|| {
            !h.bus
                .sent_containing(
                    "settled deregistration of removed generation for build-1.w1.demo-43",
                )
                .is_empty()
        })
        .await;
    assert_eq!(
        h.bus.trees().get(key).and_then(|r| r.seq),
        Some(c + 10),
        "newer generation record must be preserved"
    );

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    let owed = h.root.join("data/bridge/cleanup/w1.json");
    let dereg = h.root.join("data/bridge/cleanup/w1.deregister.json");
    assert_eq!(std::fs::read_to_string(owed).unwrap().trim(), "[]");
    assert_eq!(std::fs::read_to_string(dereg).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 P2): a bus failure after acquiring the registry mutex keeps its backoff
/// deadline even when a different contended key's lock releases early.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn bus_error_during_deregistration_stays_on_backoff() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_secs(10);
    h.opts.cleanup_retry = Duration::from_secs(300);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };
    let a1 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 44, "[claude] Assign: demo#44 Bus"),
    );
    h.bus.wait_until(|| h.bus.events(a1) == [Ev::Ack]).await;
    let a2 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 47, "[claude] Assign: demo#47 Other"),
    );
    h.bus.wait_until(|| h.bus.events(a2) == [Ev::Ack]).await;
    h.bus
        .wait_until(|| h.bus.sent_containing("work_root uses").len() == 2)
        .await;

    let key_a = "build-1.w1.demo-44";
    let key_b = "build-1.w1.demo-47";

    // Hold B's registry lock while report runs on it.
    let trees = trees_of(&h.cfg, h.git.clone());
    let held_b = FileLock::registry(trees.layout().root(), key_b)
        .await
        .unwrap();
    let reporting = {
        let bridge = bridge.clone();
        tokio::spawn(async move { hgl_ai_bridge::testing::report(&bridge).await })
    };
    hgl_ai_bridge::testing::wait_registry_lock(&bridge, key_b).await;

    // A hits a transient bus failure on deregistration: it must keep a 10s backoff.
    h.bus.fail_tree_dels(1);
    let retries_before = hgl_ai_bridge::testing::cleanup_retries(&bridge);
    let c_a = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 44, "[claude] Closed: demo#44"),
    );
    h.bus.wait_until(|| h.bus.events(c_a) == [Ev::Ack]).await;
    assert_eq!(h.bus.tree_del_attempts(), 1);
    assert_eq!(
        hgl_ai_bridge::testing::cleanup_retries(&bridge),
        retries_before,
        "guard drop after bus error must not wake retry immediately"
    );
    assert!(h.bus.trees().contains_key(key_a));

    // Close B while report holds B's mutex, then release B before A's backoff expires.
    let c_b = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 47, "[claude] Closed: demo#47"),
    );
    h.bus.wait_until(|| h.bus.events(c_b) == [Ev::Ack]).await;
    drop(held_b);
    reporting.await.unwrap();
    hgl_ai_bridge::testing::wait_cleanup_retries(&bridge, retries_before + 1).await;
    h.bus
        .wait_until(|| !h.bus.trees().contains_key(key_b))
        .await;

    // Releasing B woke only B; B's retry pass ran and left A untouched on its hub_retry backoff.
    assert!(h.bus.trees().contains_key(key_a));
    assert_eq!(
        h.bus.tree_del_attempts(),
        2,
        "releasing key B must not trigger an extra delete attempt for key A"
    );

    // Wait for A's retry pass and event once hub_retry elapses.
    hgl_ai_bridge::testing::wait_cleanup_retries(&bridge, retries_before + 2).await;
    h.bus
        .wait_until(|| !h.bus.trees().contains_key(key_a))
        .await;
    assert_eq!(h.bus.tree_del_attempts(), 3);

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    let dereg = h.root.join("data/bridge/cleanup/w1.deregister.json");
    assert_eq!(std::fs::read_to_string(dereg).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 P2): a second generation B removed while A's deregistration is still
/// deferred keeps both obligations separately so A's stale record is still deleted.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn multiple_generations_keep_separate_deregistration_debts() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(200);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };
    let a1 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 45, "[claude] Assign: demo#45 GenA"),
    );
    h.bus.wait_until(|| h.bus.events(a1) == [Ev::Ack]).await;
    h.bus
        .wait_until(|| !h.bus.sent_containing("work_root uses").is_empty())
        .await;

    let key = "build-1.w1.demo-45";
    let trees = trees_of(&h.cfg, h.git.clone());
    let held = FileLock::registry(trees.layout().root(), key)
        .await
        .unwrap();
    let reporting = {
        let bridge = bridge.clone();
        tokio::spawn(async move { hgl_ai_bridge::testing::report(&bridge).await })
    };
    hgl_ai_bridge::testing::wait_registry_lock(&bridge, key).await;

    // Close gen A while report holds the mutex.
    let c1 = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 45, "[claude] Closed: demo#45 A"),
    );
    h.bus.wait_until(|| h.bus.events(c1) == [Ev::Ack]).await;
    assert!(h.bus.trees().contains_key(key));

    // Create gen B locally without updating HGL_TREES (as when its registry write fails),
    // leaving gen A's record in HGL_TREES.
    trees
        .create(
            &seat("w1"),
            &TaskKey {
                repo: "demo".into(),
                issue: 45,
            },
            &hgl_ai_tree::Create::Implement {
                title: "GenB".into(),
                base: None,
            },
        )
        .unwrap();
    let gen_b_dir = h.work().join("w1/demo-45");
    let mut gen_b_file = hgl_ai_tree::read_task(&gen_b_dir).unwrap();
    gen_b_file.created_at = "20990101T000000Z".into();
    gen_b_file.seq = Some(c1);
    hgl_ai_tree::write_task(&gen_b_dir, &gen_b_file).unwrap();

    // Close gen B while the report still holds the mutex.
    let c2 = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 45, "[claude] Closed: demo#45 B"),
    );
    h.bus.wait_until(|| h.bus.events(c2) == [Ev::Ack]).await;

    let dereg_path = h.root.join("data/bridge/cleanup/w1.deregister.json");
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&dereg_path).unwrap()).unwrap();
    assert_eq!(
        entries.len(),
        2,
        "both generations must keep separate deregistration debts: {entries:?}"
    );

    drop(held);
    reporting.await.unwrap();
    h.bus.wait_until(|| !h.bus.trees().contains_key(key)).await;

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(dereg_path).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 P2): a pre-staged deregistration saved before local deletion recovers
/// on restart when a stop interrupted cleanup after deleting the directory.
#[tokio::test(start_paused = true)]
async fn staged_deregistration_recovers_after_stop_between_delete_and_ack() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(50);
    h.opts.cleanup_retry = Duration::from_millis(50);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 46, "[claude] Assign: demo#46 Crash"),
    );
    h.bus.wait_until(|| h.bus.events(a) == [Ev::Ack]).await;
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();

    let key = "build-1.w1.demo-46";
    let rec = h.bus.trees()[key].clone();
    let dir = h.work().join("w1/demo-46");
    let dereg_path = h.root.join("data/bridge/cleanup/w1.deregister.json");
    std::fs::create_dir_all(dereg_path.parent().unwrap()).unwrap();
    let staged = serde_json::json!([{
        "repo": "demo",
        "issue": 46,
        "review": false,
        "end": a + 1,
        "key": key,
        "record": rec,
        "deferred": false,
        "tries": 0
    }]);
    std::fs::write(&dereg_path, serde_json::to_vec_pretty(&staged).unwrap()).unwrap();
    trees_of(&h.cfg, h.git.clone())
        .remove(
            &seat("w1"),
            &TaskKey {
                repo: "demo".into(),
                issue: 46,
            },
            false,
        )
        .unwrap();
    assert!(!dir.exists());
    assert!(h.bus.trees().contains_key(key));

    let (tx, j) = h.start(&["w1"]);
    h.bus.wait_until(|| !h.bus.trees().contains_key(key)).await;
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(dereg_path).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 round 2 P2): if persisting `w1.deregister.json` fails before local
/// removal, cleanup propagates the write error, keeps the tree on disk, and completes once
/// the journal becomes writable.
#[tokio::test(start_paused = true)]
async fn failed_deregister_journal_write_keeps_tree_until_writable() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(200);
    h.opts.cleanup_retry = Duration::from_millis(200);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 48, "[claude] Assign: demo#48 Journal"),
    );
    h.bus.wait_until(|| h.bus.events(a) == [Ev::Ack]).await;
    h.bus
        .wait_until(|| !h.bus.sent_containing("work_root uses").is_empty())
        .await;

    let key = "build-1.w1.demo-48";
    let dir = h.work().join("w1/demo-48");
    assert!(dir.exists());
    assert!(h.bus.trees().contains_key(key));

    // Block saving `w1.deregister.json.tmp` while leaving `cleanup/w1.json` writable.
    let dereg_tmp = h.root.join("data/bridge/cleanup/w1.deregister.json.tmp");
    std::fs::create_dir_all(&dereg_tmp).unwrap();
    let retries_before = hgl_ai_bridge::testing::cleanup_retries(&bridge);

    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 48, "[claude] Closed: demo#48"),
    );
    h.bus.wait_until(|| h.bus.events(c) == [Ev::Ack]).await;
    assert!(dir.exists(), "tree must stay on disk when staging fails");
    assert!(
        h.bus.trees().contains_key(key),
        "registry entry must remain while tree is kept"
    );
    assert!(
        !h.bus
            .sent_containing("saving deregistration intent")
            .is_empty()
    );

    // Wait for at least one failed retry pass while blocked, confirming the tree is still kept.
    hgl_ai_bridge::testing::wait_cleanup_retries(&bridge, retries_before + 1).await;
    assert!(dir.exists());
    assert!(h.bus.trees().contains_key(key));

    // Clear the blocker and let retry_cleanup persist intent, delete the tree, and deregister.
    std::fs::remove_dir(&dereg_tmp).unwrap();
    h.bus
        .wait_until(|| !dir.exists() && !h.bus.trees().contains_key(key))
        .await;

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    let owed = h.root.join("data/bridge/cleanup/w1.json");
    let dereg = h.root.join("data/bridge/cleanup/w1.deregister.json");
    assert_eq!(std::fs::read_to_string(owed).unwrap().trim(), "[]");
    assert_eq!(std::fs::read_to_string(dereg).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 round 3 P2): when both cleanup journals fail to save, the end delivery is
/// kept unacked and out of `HGL_ENDED` so restart retries removal rather than dropping it.
#[tokio::test(start_paused = true)]
async fn failed_both_cleanup_journals_hold_end_until_writable() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_secs(300);
    h.opts.cleanup_retry = Duration::from_secs(300);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 49, "[claude] Assign: demo#49 Both"),
    );
    h.bus.wait_until(|| h.bus.events(a) == [Ev::Ack]).await;
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();

    let key = "build-1.w1.demo-49";
    let dir = h.work().join("w1/demo-49");
    assert!(dir.exists());
    assert!(h.bus.trees().contains_key(key));

    // Block both `w1.deregister.json.tmp` and `w1.json.tmp`.
    let dereg_tmp = h.root.join("data/bridge/cleanup/w1.deregister.json.tmp");
    let owed_tmp = h.root.join("data/bridge/cleanup/w1.json.tmp");
    std::fs::create_dir_all(&dereg_tmp).unwrap();
    std::fs::create_dir_all(&owed_tmp).unwrap();

    let (tx, j) = h.start(&["w1"]);
    let c = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 49, "[claude] Closed: demo#49"),
    );
    h.bus
        .wait_until(|| {
            !h.bus
                .sent_containing("saving deregistration intent")
                .is_empty()
        })
        .await;
    assert!(
        !h.bus.events(c).contains(&Ev::Ack),
        "end delivery must stay unacked when cleanup debt could not be saved: {:?}",
        h.bus.events(c)
    );
    assert_eq!(h.bus.ended("w1", "demo", 49), None);
    assert!(dir.exists());
    assert!(h.bus.trees().contains_key(key));

    // Stop without recovery, unblock storage, and restart: the end is redelivered and cleans up.
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    assert!(dir.exists());
    assert!(h.bus.trees().contains_key(key));

    std::fs::remove_dir(&dereg_tmp).unwrap();
    std::fs::remove_dir(&owed_tmp).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| {
            h.bus.events(c).contains(&Ev::Ack) && !dir.exists() && !h.bus.trees().contains_key(key)
        })
        .await;
    assert_eq!(h.bus.ended("w1", "demo", 49), Some(c));
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    let owed = h.root.join("data/bridge/cleanup/w1.json");
    let dereg = h.root.join("data/bridge/cleanup/w1.deregister.json");
    if owed.exists() {
        assert_eq!(std::fs::read_to_string(owed).unwrap().trim(), "[]");
    }
    assert_eq!(std::fs::read_to_string(dereg).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 round 3 P2): after restart with both an owed local removal (still
/// failing) and a pre-staged deregistration journal, local removal owns the retry and the
/// suspended deregistration deadline does not cause immediate continuous retries.
#[tokio::test(start_paused = true)]
async fn owed_removal_and_staged_deregistration_suspend_after_restart() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_secs(60);
    h.opts.cleanup_retry = Duration::from_secs(60);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 50, "[claude] Assign: demo#50 Restart"),
    );
    h.bus.wait_until(|| h.bus.events(a) == [Ev::Ack]).await;
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();

    let key = "build-1.w1.demo-50";
    let dir = h.work().join("w1/demo-50");
    std::fs::write(dir.join("src/wip.txt"), "unsaved\n").unwrap();
    let salvage = h.work().join("salvage");
    std::fs::write(&salvage, "not a directory").unwrap();

    // Seed both journals before restart to simulate a stop after staging before removal finished.
    let rec = h.bus.trees()[key].clone();
    let owed_path = h.root.join("data/bridge/cleanup/w1.json");
    let dereg_path = h.root.join("data/bridge/cleanup/w1.deregister.json");
    std::fs::create_dir_all(owed_path.parent().unwrap()).unwrap();
    let owed_json = serde_json::json!([{
        "repo": "demo",
        "issue": 50,
        "review": false,
        "end": a + 1,
        "error": "salvage failed",
        "tries": 1
    }]);
    let dereg_json = serde_json::json!([{
        "repo": "demo",
        "issue": 50,
        "review": false,
        "end": a + 1,
        "key": key,
        "record": rec,
        "deferred": false,
        "tries": 0
    }]);
    std::fs::write(&owed_path, serde_json::to_vec_pretty(&owed_json).unwrap()).unwrap();
    std::fs::write(&dereg_path, serde_json::to_vec_pretty(&dereg_json).unwrap()).unwrap();

    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };

    // Wait for the initial startup cleanup pass (which retries local removal and fails).
    hgl_ai_bridge::testing::wait_cleanup_retries(&bridge, 1).await;
    assert!(dir.exists());
    assert_eq!(h.bus.tree_del_attempts(), 0);

    // Further serve_inbox turns must not leave an expired cleanup deadline or re-enter cleanup.
    let probe = h
        .bus
        .push("w1", note(Kind::Closed, "w1", 992, "Probe unrelated note"));
    h.bus.wait_until(|| h.bus.events(probe) == [Ev::Ack]).await;
    assert_eq!(
        hgl_ai_bridge::testing::cleanup_due_delay(&bridge),
        Some(h.opts.cleanup_retry),
        "next cleanup pass must be scheduled at cleanup_retry, not left expired"
    );
    assert_eq!(
        hgl_ai_bridge::testing::cleanup_retries(&bridge),
        1,
        "suspended deregistration must not trigger continuous cleanup retries"
    );

    // Unblock salvage and await the scheduled retry pass removing the tree and deregistering it.
    std::fs::remove_file(&salvage).unwrap();
    hgl_ai_bridge::testing::wait_cleanup_retries(&bridge, 2).await;
    h.bus
        .wait_until(|| !dir.exists() && !h.bus.trees().contains_key(key))
        .await;

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(owed_path).unwrap().trim(), "[]");
    assert_eq!(std::fs::read_to_string(dereg_path).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 round 4 P2): an older removed generation A is not suppressed at startup by
/// an owed removal for a newer local generation B at the same key, and still settles if B is
/// closed and removed before the first cleanup pass runs.
#[tokio::test(start_paused = true)]
async fn older_deregistration_not_suppressed_by_newer_owed_generation_after_restart() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_secs(60);
    h.opts.cleanup_retry = Duration::from_secs(60);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a1 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 52, "[claude] Assign: demo#52 GenA"),
    );
    h.bus.wait_until(|| h.bus.events(a1) == [Ev::Ack]).await;
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();

    let key = "build-1.w1.demo-52";
    let dir = h.work().join("w1/demo-52");
    let rec_a = h.bus.trees()[key].clone();
    let trees = trees_of(&h.cfg, h.git.clone());
    trees
        .remove(
            &seat("w1"),
            &TaskKey {
                repo: "demo".into(),
                issue: 52,
            },
            false,
        )
        .unwrap();
    assert!(!dir.exists());

    // Recreate gen B locally without replacing A in HGL_TREES, then seed both journals:
    // A in w1.deregister.json (older generation) and B in w1.json (newer owed local removal).
    trees
        .create(
            &seat("w1"),
            &TaskKey {
                repo: "demo".into(),
                issue: 52,
            },
            &hgl_ai_tree::Create::Implement {
                title: "GenB".into(),
                base: None,
            },
        )
        .unwrap();
    let mut file_b = hgl_ai_tree::read_task(&dir).unwrap();
    file_b.created_at = "20990101T000000Z".into();
    file_b.seq = Some(a1);
    hgl_ai_tree::write_task(&dir, &file_b).unwrap();

    let owed_path = h.root.join("data/bridge/cleanup/w1.json");
    let dereg_path = h.root.join("data/bridge/cleanup/w1.deregister.json");
    std::fs::create_dir_all(owed_path.parent().unwrap()).unwrap();
    std::fs::write(
        &owed_path,
        serde_json::to_vec_pretty(&serde_json::json!([{
            "repo": "demo",
            "issue": 52,
            "review": false,
            "end": a1,
            "error": "salvage failed",
            "tries": 1
        }]))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &dereg_path,
        serde_json::to_vec_pretty(&serde_json::json!([{
            "repo": "demo",
            "issue": 52,
            "review": false,
            "end": a1 + 1,
            "key": key,
            "record": rec_a,
            "deferred": true,
            "tries": 1
        }]))
        .unwrap(),
    )
    .unwrap();

    // Enqueue a later close for B before restart so end_task removes B and settles w1.json
    // before retry_cleanup's first pass runs. A's generation-checked delete must still run.
    let c2 = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 52, "[claude] Closed: demo#52 B"),
    );
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| {
            h.bus.events(c2) == [Ev::Ack]
                && !dir.exists()
                && !h.bus.trees().contains_key(key)
                && !h
                    .bus
                    .sent_containing(
                        "settled deregistration of removed generation for build-1.w1.demo-52",
                    )
                    .is_empty()
        })
        .await;

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(owed_path).unwrap().trim(), "[]");
    assert_eq!(std::fs::read_to_string(dereg_path).unwrap().trim(), "[]");
}

/// hgl-ai#1887 (r22 round 4 P2): a deferred end delivery must check for queued reassignments
/// before deleting a retained tree when storage recovers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deferred_end_does_not_remove_tree_reused_by_queued_reassignment() {
    use tokio::io::AsyncReadExt;

    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(200);
    h.opts.cleanup_retry = Duration::from_secs(30);
    h.opts.shutdown_grace = Duration::from_millis(50);
    h.opts.kill_grace = Duration::from_millis(50);
    let started_fifo = h.calls.join("started.fifo");
    let hold_fifo = h.calls.join("hold.fifo");
    for p in [&started_fifo, &hold_fifo] {
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: NUL-terminated path inside our test's temporary directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" -eq 2 ]; then printf 'x' > '{started}'; read -r _ < '{hold}'; fi\ncat '{f}'",
            started = started_fifo.display(),
            hold = hold_fifo.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };
    let a1 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 53, "[claude] Assign: demo#53 Retained"),
    );
    h.bus.wait_until(|| h.bus.events(a1) == [Ev::Ack]).await;
    let dir53 = h.work().join("w1/demo-53");
    let key53 = "build-1.w1.demo-53";
    assert!(dir53.exists() && h.bus.trees().contains_key(key53));

    // Occupy the seat with an unrelated task so a queued reassignment on demo#53 stays pending.
    let mut started_rx = tokio::net::unix::pipe::OpenOptions::new()
        .open_receiver(&started_fifo)
        .unwrap();
    let _busy = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 98, "[claude] Assign: demo#98 Busy"),
    );
    let mut byte = [0u8; 1];
    started_rx.read_exact(&mut byte).await.unwrap();

    // Fail both cleanup journals so c2 defers in st.deferred, then unblock storage and queue
    // a newer reassignment a3 on demo#53 while demo#98 is still running.
    let dereg_tmp = h.root.join("data/bridge/cleanup/w1.deregister.json.tmp");
    let owed_tmp = h.root.join("data/bridge/cleanup/w1.json.tmp");
    std::fs::create_dir_all(&dereg_tmp).unwrap();
    std::fs::create_dir_all(&owed_tmp).unwrap();
    let c2 = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 53, "[claude] Closed: demo#53"),
    );
    h.bus
        .wait_until(|| {
            !h.bus
                .sent_containing("saving deregistration intent")
                .is_empty()
        })
        .await;

    std::fs::remove_dir(&dereg_tmp).unwrap();
    std::fs::remove_dir(&owed_tmp).unwrap();
    let a3 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 53, "[claude] Assign: demo#53 Reused"),
    );
    let probe = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 994, "Ensure a3 reached pending"),
    );
    h.bus.wait_until(|| h.bus.events(probe) == [Ev::Ack]).await;

    // Wait for c2's deferred retry to run and ack while demo#98 is still holding the seat.
    h.bus.wait_until(|| h.bus.events(c2) == [Ev::Ack]).await;
    assert!(
        dir53.exists(),
        "deferred end must not delete a retained tree needed by queued reassignment a3"
    );
    assert!(h.bus.trees().contains_key(key53));

    // Unblock demo#98 and confirm a3 runs its turn in the retained tree.
    tokio::task::spawn_blocking(move || std::fs::write(&hold_fifo, b"go\n").unwrap())
        .await
        .unwrap();
    h.bus.wait_until(|| h.bus.events(a3) == [Ev::Ack]).await;
    assert_eq!(hgl_ai_tree::read_task(&dir53).unwrap().assign_seq, Some(a3));

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
}

/// hgl-ai#1887 (r22 round 4 P3): a branch-scoped landing with a surviving review tree does not
/// cache its end locally, yet must not send duplicate cleanup failure receipts across retries.
#[tokio::test(start_paused = true)]
async fn branch_scoped_landing_deduplicates_journal_outage_receipt() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(100);
    h.opts.cleanup_retry = Duration::from_secs(60);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let (tx, rx) = watch::channel(RunState::Serving);
    let j = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.run(&[seat("w1")], rx).await })
    };
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 54, "[claude] Assign: demo#54 Branch"),
    );
    let mut rv = note(Kind::Review, "w1", 54, "[claude] Review: demo#54");
    rv.head = Some(
        h.git
            .run(&h.seed, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string(),
    );
    let r = h.bus.push("w1", rv);
    h.bus
        .wait_until(|| h.bus.events(a) == [Ev::Ack] && h.bus.events(r) == [Ev::Ack])
        .await;

    let dereg_tmp = h.root.join("data/bridge/cleanup/w1.deregister.json.tmp");
    let owed_tmp = h.root.join("data/bridge/cleanup/w1.json.tmp");
    std::fs::create_dir_all(&dereg_tmp).unwrap();
    std::fs::create_dir_all(&owed_tmp).unwrap();

    // Branch-scoped landing for the implementor tree while the review tree survives (protected).
    let l = h.bus.push("w1", landed_for(&h, "w1", 54, false));
    hgl_ai_bridge::testing::wait_deferred_retries(&bridge, 2).await;
    assert_eq!(
        h.bus.sent_containing("saving deregistration intent").len(),
        1,
        "initial journal-outage receipt must be deduplicated across deferred retries"
    );

    std::fs::remove_dir(&dereg_tmp).unwrap();
    std::fs::remove_dir(&owed_tmp).unwrap();
    let dir54 = h.work().join("w1/demo-54");
    h.bus
        .wait_until(|| h.bus.events(l) == [Ev::Ack] && !dir54.exists())
        .await;
    assert!(!h.bus.sent_containing("removed demo-54").is_empty());

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
}
