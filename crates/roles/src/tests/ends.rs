use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_for_an_absent_tree_neither_reaps_nor_creates_locks() {
    let h = harness();
    let dir = h.work().join("w1/demo-77");
    let path = FileLock::try_turn(&h.work(), &dir)
        .unwrap()
        .unwrap()
        .path()
        .to_owned();
    let mut other = unrelated_holder(&path);
    let (tx, j) = h.start(&["w1"]);
    let end = h.bus.push("w1", note(Kind::Closed, "w1", 77, "closed"));
    assert_eq!(h.bus.wait_settled(end).await, [Ev::Ack]);
    stop(tx, j).await;
    assert!(other.wait().unwrap().success());
    assert!(owed(&h, 77).is_none());
    assert!(!dir.exists());
    let turns = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| hgl_ai_config::work_locks::is_turn_lock(&e.file_name().to_string_lossy()))
        .count();
    assert_eq!(turns, 1, "no review lock was created");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleanup_keeps_an_unlisted_holder_and_ignores_a_legacy_link_on_retry() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(300);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push("w1", note(Kind::Assign, "w1", 77, "first turn"));
    assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
    let dir = h.work().join("w1/demo-77");
    let outside = h.root.join("outside");
    std::fs::write(&outside, "unchanged").unwrap();
    let mut other = unrelated_holder(&outside);
    std::os::unix::fs::symlink(&outside, dir.join("turn.lock")).unwrap();
    // The listing excludes this process. An empty result cannot prove release.
    let held = FileLock::try_turn(&h.work(), &dir).unwrap().unwrap();
    let path = held.path().to_owned();
    let end = h.bus.push("w1", note(Kind::Closed, "w1", 77, "closed"));
    assert_eq!(h.bus.wait_settled(end).await, [Ev::Ack]);
    assert!(dir.join("task.json").is_file());
    assert!(
        owed(&h, 77).unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("holder not found")
    );
    drop(held);
    h.bus
        .wait_until(|| {
            !h.bus
                .sent_containing("Cleanup: demo#77: removed")
                .is_empty()
        })
        .await;
    stop(tx, j).await;
    assert!(!dir.exists());
    assert_eq!(std::fs::read(path).unwrap(), b"");
    assert!(other.wait().unwrap().success());
}

#[tokio::test(start_paused = true)]
async fn invalid_repository_cleanups_are_reported_once_and_forgotten() {
    let h = harness();
    let old_end = h.bus.push("w2", note(Kind::Note, "w2", 1, "unserved"));
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::json!([
            {"repo":"owner/demo","issue":7,"review":false,"end":old_end,"error":"invalid repo","tries":8},
            {"repo":"owner/demo","issue":7,"review":true,"end":old_end,"error":"invalid repo","tries":8}
        ]).to_string(),
    )
    .unwrap();

    h.bus.lose_send_reply(Kind::Done, 1);
    let (tx, bridge) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("owner/demo#7").is_empty())
        .await;
    assert_eq!(h.bus.sent_containing("owner/demo#7").len(), 1);
    assert_ne!(std::fs::read_to_string(&path).unwrap(), "[]");
    stop(tx, bridge).await;

    h.bus.expire_dup_window();
    let next_end = h.bus.push("w2", note(Kind::Note, "w2", 2, "unserved"));
    let mut owed: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    owed.push(serde_json::json!({
        "repo":"owner/demo", "issue":8, "review":false, "end":next_end,
        "error":"invalid repo", "tries":1
    }));
    std::fs::write(&path, serde_json::to_vec(&owed).unwrap()).unwrap();
    let (tx, bridge) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("owner/demo#8").is_empty())
        .await;
    assert_eq!(h.bus.sent_containing("owner/demo#7").len(), 1);
    assert_eq!(h.bus.sent_containing("owner/demo#8").len(), 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[]");
    stop(tx, bridge).await;
}

#[tokio::test(start_paused = true)]
async fn upgrade_reconciles_only_the_task_in_the_legacy_invalid_report() {
    use hgl_ai_bridge::bus::InboxBus;
    // A carried A/40 can be reported at B/5. A live end on B/40
    // must still reject that same earlier publication (next test).
    for (origin, stream, tail) in [(0, 10, 40), (10, 20, 4), (10, 20, 40)] {
        let h = harness();
        let prior = Note::new(
            seat("w1"),
            seat("claude"),
            Kind::Done,
            "[bridge] old-host/w1: Cleanup: owner/demo#7 (seq 40) dropped because the repository name is invalid.",
        );
        if origin == 10 && tail == 40 {
            // A different task used the same legacy ID at B/5, before
            // the carried report was accepted at B/41.
            h.bus
                .deliver_in_stream("w2", stream, 4, 1, note(Kind::Note, "w2", 1, "unserved"));
            let mut collision = prior.clone();
            collision.body = collision.body.replace("#7", "#9");
            h.bus
                .send_with_id(&collision, "invalid-cleanup/w1/40")
                .await
                .unwrap();
            h.bus.expire_dup_window();
        }
        h.bus
            .deliver_in_stream("w2", stream, tail, 1, note(Kind::Note, "w2", 1, "unserved"));
        h.bus.lose_send_reply(Kind::Done, 1);
        h.bus
            .send_with_id(&prior, "invalid-cleanup/w1/40")
            .await
            .unwrap_err();
        h.bus.expire_dup_window();
        let path = h.root.join("data/bridge/cleanup/w1.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::json!([
        {"repo":"owner/demo","issue":7,"review":false,"end":40,"end_stream":origin,"error":"invalid repo","tries":1},
        {"repo":"owner/demo","issue":8,"review":false,"end":40,"end_stream":origin,"error":"invalid repo","tries":1}
    ]).to_string()).unwrap();
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .wait_until(|| !h.bus.sent_containing("owner/demo#8").is_empty())
            .await;
        stop_after_fetch(tx, j).await;
        assert_eq!(h.bus.sent_containing("owner/demo#7").len(), 1);
        assert_eq!(h.bus.sent_containing("owner/demo#8").len(), 1);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
    }
}

#[tokio::test(start_paused = true)]
async fn a_live_invalid_end_ignores_earlier_or_suffix_only_legacy_reports() {
    use hgl_ai_bridge::bus::InboxBus;
    for earlier in [true, false] {
        let h = harness();
        let mut end = note(Kind::Closed, "w1", 7, "closed");
        end.repo = Some("owner/demo".into());
        if !earlier {
            h.bus.deliver_in_stream("w1", 20, 40, 1, end.clone());
        }
        let repo = if earlier {
            "owner/demo"
        } else {
            "team/w1: Cleanup: owner/demo"
        };
        let old = Note::new(
            seat("w1"),
            seat("claude"),
            Kind::Done,
            format!(
                "[bridge] old-host/w1: Cleanup: {repo}#7 (seq 40) dropped because the repository name is invalid."
            ),
        );
        h.bus
            .send_with_id(&old, "invalid-cleanup/w1/40")
            .await
            .unwrap();
        if earlier {
            h.bus.deliver_in_stream("w1", 20, 40, 1, end);
        }
        let (tx, j) = h.start(&["w1"]);
        assert_eq!(h.bus.wait_settled(40).await, [Ev::Ack]);
        stop_after_fetch(tx, j).await;
        assert_eq!(h.bus.sent_containing("owner/demo#7").len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn invalid_cleanup_reports_distinguish_reused_end_sequences() {
    let h = harness();
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"[{"repo":"owner/demo","issue":7,"review":false,"end":40,"end_stream":10,"error":"invalid repo","tries":1}]"#).unwrap();
    let mut end = note(Kind::Closed, "w1", 8, "closed");
    end.repo = Some("owner/demo".into());
    h.bus.deliver_in_stream("w1", 20, 40, 1, end.clone());
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("startup drain settled", || h.bus.events(40) == [Ev::Ack])
        .await;
    h.bus
        .wait_until(|| !h.bus.sent_containing("owner/demo#7").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    h.bus.expire_dup_window();
    h.bus.deliver_in_stream("w1", 20, 40, 2, end);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("replay settled", || h.bus.events(40) == [Ev::Ack, Ev::Ack])
        .await;
    stop_after_fetch(tx, j).await;
    for issue in [7, 8] {
        assert_eq!(
            h.bus.sent_containing(&format!("owner/demo#{issue}")).len(),
            1
        );
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

#[tokio::test(start_paused = true)]
async fn invalid_repository_closed_preserves_legacy_end_suppression() {
    let h = harness();
    let mut older = note(Kind::Note, "w1", 7, "an older note");
    older.repo = Some("owner/demo".into());
    let earlier = h.bus.push("w2", note(Kind::Note, "w2", 1, "unserved"));
    let mut close = note(Kind::Closed, "w1", 7, "closed");
    close.repo.clone_from(&older.repo);
    h.bus.lose_send_reply(Kind::Done, 1);
    let (tx, bridge) = h.start(&["w1"]);
    let end = h.bus.push("w1", close.clone());
    h.bus
        .wait_until(|| !h.bus.sent_containing("owner/demo#7").is_empty())
        .await;
    assert!(h.bus.events(end).is_empty());
    assert_eq!(h.bus.ended("w1", "owner/demo", 7), Some(end));
    stop(tx, bridge).await;

    h.bus.expire_dup_window();
    let (tx, bridge) = h.start(&["w1"]);
    h.bus.redeliver("w1", end, close);
    h.bus
        .wait_until(|| h.bus.events(end).contains(&Ev::Ack))
        .await;
    assert_eq!(h.bus.sent_containing("owner/demo#7").len(), 1);
    h.bus.redeliver("w1", earlier, older);
    assert_eq!(h.bus.wait_settled(earlier).await, [Ev::Ack]);
    assert!(h.calls("codex").is_empty());
    stop(tx, bridge).await;
}

#[tokio::test(start_paused = true)]
async fn a_note_sent_before_its_task_ended_is_acked_without_a_turn() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 20, "[claude] Assign: demo#20 Twenty");
    let a = h.bus.push("w1", assign.clone());
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let l = h.bus.push("w1", landed_for(&h, "w1", 20, false));
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-20");
    assert!(!dir.exists());
    // JetStream hands the assign out again after the end (a redelivery, a moved seat).
    h.bus.redeliver("w1", a, assign.clone());
    paused_until("acked again", || h.bus.events(a) == [Ev::Ack, Ev::Ack]).await;
    settle(Duration::from_millis(300)).await;
    assert_eq!(h.calls("codex").len(), 1, "no turn for the ended task");
    assert!(!dir.exists(), "no tree for the ended task");
    stop_paused(tx, j).await;

    // Remembered across a restart (under data_dir).
    let (tx, j) = h.start(&["w1"]);
    h.bus.redeliver("w1", a, assign.clone());
    paused_until("acked after the restart", || h.bus.events(a).len() == 3).await;
    settle(Duration::from_millis(300)).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(!dir.exists());
    // An `assign` sent after the end starts the task again.
    let again = h.bus.push("w1", assign);
    paused_until("the new assign runs", || h.bus.events(again) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    assert!(dir.exists());
    stop_paused(tx, j).await;
}

/// The seat moves to another host after its task ended: the hub's `HGL_ENDED` record, not
/// the first host's cache, tells the new host the redelivered assignment is moot.
#[tokio::test(start_paused = true)]
async fn a_seat_moved_to_another_host_keeps_its_ended_tasks() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let assign = note(
        Kind::Assign,
        "w1",
        21,
        "[claude] Assign: demo#21 Twenty-one",
    );
    let a = h.bus.push("w1", assign.clone());
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let l = h.bus.push("w1", landed_for(&h, "w1", 21, false));
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert_eq!(
        h.bus.ended("w1", "demo", 21),
        Some(l),
        "recorded on the hub"
    );
    stop_paused(tx, j).await;

    let b = h.other_host("build-2");
    let (tx, j) = h.start_with(&b, &["w1"]);
    h.bus.redeliver("w1", a, assign.clone());
    paused_until("acked on the new host", || {
        h.bus.events(a) == [Ev::Ack, Ev::Ack]
    })
    .await;
    settle(Duration::from_millis(300)).await;
    assert_eq!(h.calls("codex").len(), 1, "no turn for the ended task");
    let dir_b = h.root.join("build-2/work/w1/demo-21");
    assert!(!dir_b.exists(), "no tree for the ended task");
    assert!(
        !h.root.join("build-2/data/bridge/ended/w1.json").exists(),
        "the new host's cache had no record of it"
    );
    // An `assign` sent after the end starts the task again, on the new host.
    let again = h.bus.push("w1", assign);
    paused_until("the new assign runs", || h.bus.events(again) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    assert!(dir_b.exists());
    stop_paused(tx, j).await;
}

/// Without the hub's `HGL_ENDED`, no turn starts for a task and no end is acked unrecorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ended_tasks_wait_for_the_hub() {
    let mut h = harness();
    // The fake hub stays down until the assertions below observe the held note.
    h.opts.hub_retry = Duration::from_millis(300);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    h.bus.ended_down(true, false);
    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            22,
            "[claude] Assign: demo#22 Twenty-two",
        ),
    );
    // Held, kept alive, no delivery spent (PROTO-8).
    eventually("held while the hub cannot say", || h.bus.progressed(a)).await;
    assert!(h.bus.events(a).is_empty(), "{:?}", h.bus.events(a));
    assert!(h.calls("codex").is_empty());
    h.bus.ended_down(false, false);
    eventually("run once the hub answers", || {
        h.bus.events(a).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);

    // The end cannot be recorded: the tree goes at once, the note is held and done again.
    h.bus.ended_down(false, true);
    let l = h.bus.push("w1", landed_for(&h, "w1", 22, false));
    eventually("landed held", || {
        h.bus.progressed(l) && !h.work().join("w1/demo-22").exists()
    })
    .await;
    assert!(h.bus.events(l).is_empty(), "{:?}", h.bus.events(l));
    h.bus.ended_down(false, false);
    eventually("landed acked once recorded", || {
        h.bus.events(l).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(h.bus.ended("w1", "demo", 22), Some(l));
    assert_eq!(
        h.bus.sent_containing("Cleanup: demo#22").len(),
        1,
        "one cleanup receipt"
    );
    stop(tx, j).await;
}

/// A `landed` delivered again after its end was recorded (its ack was lost), once a newer
/// `assign` restarted the task: acked, and the restart's turn and tree are left alone.
#[tokio::test(start_paused = true)]
async fn a_redelivered_end_leaves_a_restarted_task_running() {
    let h = harness();
    let (pid, gate) = held_after_the_first(&h);
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 40, "[claude] Assign: demo#40 Forty");
    let a = h.bus.push("w1", assign.clone());
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let landed = landed_for(&h, "w1", 40, false);
    let l = h.bus.push("w1", landed.clone());
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-40");
    assert!(!dir.exists());
    let again = h.bus.push("w1", assign);
    paused_until("the restart runs", || pid.exists()).await;
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(again));

    h.bus.redeliver("w1", l, landed);
    paused_until("acked again", || h.bus.events(l) == [Ev::Ack, Ev::Ack]).await;
    settle(Duration::from_millis(300)).await;
    assert!(alive(pid_in(&pid)), "the restart's turn still runs");
    assert!(dir.join("src").exists(), "and its tree stays");
    assert!(h.bus.events(again).is_empty());
    assert_eq!(h.bus.sent_containing("Cleanup: demo#40").len(), 1);
    std::fs::write(&gate, "").unwrap();
    paused_until("the restart acked", || h.bus.events(again) == [Ev::Ack]).await;
    assert!(dir.exists());
    stop_paused(tx, j).await;
}

/// A `landed` whose end could not be recorded (held) is done again after a newer `assign`
/// restarted the task: the restart is left alone, and the end is then recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_redelivered_before_it_was_recorded_leaves_a_restart_alone() {
    let mut h = harness();
    // Room for the restart to start while the end waits for the hub.
    h.opts.hub_retry = Duration::from_millis(300);
    let (pid, gate) = held_after_the_first(&h);
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 41, "[claude] Assign: demo#41 Forty-one");
    let a = h.bus.push("w1", assign.clone());
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    h.bus.ended_down(false, true);
    let l = h.bus.push("w1", landed_for(&h, "w1", 41, false));
    let dir = h.work().join("w1/demo-41");
    eventually("landed held, its tree removed", || !dir.exists()).await;
    assert!(h.bus.events(l).is_empty(), "{:?}", h.bus.events(l));
    let again = h.bus.push("w1", assign);
    eventually("the restart runs", || pid.exists()).await;
    h.bus.ended_down(false, false);
    eventually("the end recorded", || {
        h.bus.events(l).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(h.bus.ended("w1", "demo", 41), Some(l));
    assert!(alive(pid_in(&pid)), "the restart's turn still runs");
    assert!(dir.join("src").exists(), "and its tree stays");
    assert!(h.bus.events(again).is_empty());
    assert_eq!(h.bus.sent_containing("Cleanup: demo#41").len(), 1);
    std::fs::write(&gate, "").unwrap();
    eventually("the restart acked", || h.bus.events(again) == [Ev::Ack]).await;
    stop(tx, j).await;
}

/// An end delivered late, while a newer note of the task runs in the tree made before the
/// end: the tree goes, and the newer note is handed back and runs again, not dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_end_hands_back_the_newer_notes_of_the_turn_it_stops() {
    let h = harness();
    let pid = h.calls.join("pid");
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" -eq 2 ]; then echo $$ > '{p}.new' && mv '{p}.new' '{p}'; sleep 60; fi\ncat '{f}'",
            p = pid.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 50, "[claude] Assign: demo#50 Fifty"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    // Sent next, delivered after the question below.
    let landed = landed_for(&h, "w1", 50, false);
    let l = h.bus.push("nobody", landed.clone());
    let q = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 50, "[claude] Question: still there?"),
    );
    eventually("the question's turn runs", || pid.exists()).await;
    h.bus.redeliver("w1", l, landed);
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert!(!h.work().join("w1/demo-50").exists());
    eventually("the question handed back, then run again", || {
        h.bus.events(q) == [Ev::Nak(Duration::from_millis(50)), Ev::Ack]
    })
    .await;
    assert!(!alive(pid_in(&pid)));
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[2].cwd,
        h.work().join("w1/_inbox").display().to_string()
    );
    stop(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn landing_one_branch_keeps_another_tree_for_the_same_issue() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let mut cfg = h.cfg.clone();
    let mut second_seat = cfg.seats[0].clone();
    second_seat.name = seat("w2");
    cfg.seats.push(second_seat);
    let (tx, j) = h.start_with(&cfg, &["w1", "w2"]);
    for seat in ["w1", "w2"] {
        let a = h.bus.push(
            seat,
            note(Kind::Assign, seat, 626, "[codex] Assign: demo#626 Fix"),
        );
        eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    }
    let first = h.work().join("w1/demo-626");
    let second = h.work().join("w2/demo-626");
    let branch = hgl_ai_tree::read_task(&first).unwrap().branch.unwrap();
    let mut other = hgl_ai_tree::read_task(&second).unwrap();
    other.branch = Some("codex/q626-other-pr".into());
    hgl_ai_tree::write_task(&second, &other).unwrap();
    for seat in ["w1", "w2"] {
        let mut landed = note(Kind::Landed, seat, 626, "[codex] Landed: demo#7");
        landed.branch = Some(branch.clone());
        landed.head = Some("a".repeat(40));
        let l = h.bus.push(seat, landed);
        eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    }
    assert!(!first.exists());
    assert!(second.exists(), "the other PR's tree must remain");
    assert_eq!(h.bus.ended("w2", "demo", 626), None);
    stop(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branchless_landing_does_not_remove_an_unidentified_tree() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 627, "[codex] Assign: demo#627"),
    );
    eventually("assigned", || h.bus.events(a) == [Ev::Ack]).await;
    let l = h.bus.push(
        "w1",
        note(Kind::Landed, "w1", 627, "[codex] Landed: demo#20"),
    );
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert!(h.work().join("w1/demo-627").exists());
    assert_eq!(h.bus.ended("w1", "demo", 627), None);
    stop(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn landing_leaves_a_tree_checked_out_on_another_branch() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 628, "[codex] Assign: demo#628"),
    );
    eventually("assigned", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-628");
    let landed = landed_for(&h, "w1", 628, false);
    h.git
        .run(&dir.join("src"), ["checkout", "-b", "claude/other-pr"])
        .unwrap();
    let l = h.bus.push("w1", landed);
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert!(dir.join("src").exists());
    assert_eq!(h.bus.ended("w1", "demo", 628), None);
    stop(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn landing_resumes_a_removal_with_its_record_set_aside() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 629, "[codex] Assign: demo#629"),
    );
    eventually("assigned", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-629");
    let landed = landed_for(&h, "w1", 629, false);
    std::fs::rename(
        dir.join(hgl_ai_tree::TASK_FILE),
        dir.join(hgl_ai_tree::REMOVING_FILE),
    )
    .unwrap();
    std::fs::write(dir.join(hgl_ai_tree::TASK_FILE), "invalid").unwrap();
    assert!(hgl_ai_tree::read_task_or_removing(&dir).is_err());
    std::fs::remove_file(dir.join(hgl_ai_tree::TASK_FILE)).unwrap();
    let l = h.bus.push("w1", landed);
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert!(!dir.exists());
    stop(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_controller_or_coordinator_can_end_a_task() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 630, "[claude] Assign: demo#630"),
    );
    eventually("assigned", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-630");
    for kind in [Kind::Closed, Kind::Landed] {
        let mut forged = note(kind, "w1", 630, "[w2] task ended");
        forged.sender = seat("w2");
        let n = h.bus.push("w1", forged);
        eventually("foreign end terminated", || h.bus.events(n) == [Ev::Term]).await;
        assert!(dir.exists());
        assert_eq!(h.bus.ended("w1", "demo", 630), None);
    }
    let n = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 630, "[claude] Closed: demo#630"),
    );
    eventually("controller end acked", || h.bus.events(n) == [Ev::Ack]).await;
    assert!(!dir.exists());
    assert_eq!(h.bus.ended("w1", "demo", 630), Some(n));
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 631, "[claude] Assign: demo#631"),
    );
    eventually("second assignment", || h.bus.events(a) == [Ev::Ack]).await;
    let mut closed = note(Kind::Closed, "w1", 631, "[coord] Closed: demo#631");
    closed.sender = seat("coord");
    let n = h.bus.push("w1", closed);
    eventually("coordinator end acked", || h.bus.events(n) == [Ev::Ack]).await;
    assert!(!h.work().join("w1/demo-631").exists());
    assert_eq!(h.bus.ended("w1", "demo", 631), Some(n));
    stop(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retried_landing_records_its_end_before_ack_with_a_different_restart() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(100);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 632, "[claude] Assign: demo#632");
    let a = h.bus.push("w1", assign.clone());
    eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
    h.bus.ended_down(false, true);
    let l = h.bus.push("w1", landed_for(&h, "w1", 632, false));
    let dir = h.work().join("w1/demo-632");
    eventually("removal and failed end write", || {
        !dir.exists() && h.bus.ended_put_attempts() > 0
    })
    .await;
    assert!(h.bus.events(l).is_empty());
    let again = h.bus.push("w1", assign);
    // The same outage also blocks the shared assignment receipt. The
    // checkout can finish locally, but neither delivery can ACK yet.
    h.bus
        .until("restart registered", || {
            h.bus
                .trees()
                .get("build-1.w1.demo-632")
                .is_some_and(|r| r.assign_done_seq == Some(again))
        })
        .await;
    assert!(h.bus.events(again).is_empty());
    let src = dir.join("src");
    h.git
        .run(&src, ["checkout", "-b", "claude/other-pr"])
        .unwrap();
    let mut file = hgl_ai_tree::read_task(&dir).unwrap();
    file.branch = Some("claude/other-pr".into());
    file.local_branch = None;
    hgl_ai_tree::write_task(&dir, &file).unwrap();
    let before = h.bus.ended_put_attempts();
    eventually("retry attempts the hub write or acks", || {
        h.bus.ended_put_attempts() > before || h.bus.events(l).contains(&Ev::Ack)
    })
    .await;
    assert!(
        h.bus.events(l).is_empty(),
        "no ack before the hub records the end"
    );
    assert!(h.bus.ended_put_attempts() > before);
    assert!(dir.exists());
    h.bus.ended_down(false, false);
    eventually("end recorded and acked", || h.bus.events(l) == [Ev::Ack]).await;
    h.bus
        .until("restart receipt recovered", || {
            h.bus.events(again) == [Ev::Ack]
        })
        .await;
    assert_eq!(h.bus.ended("w1", "demo", 632), Some(l));
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().branch.as_deref(),
        Some("claude/other-pr")
    );
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(again));
    stop(tx, j).await;
}

/// hgl-ai#467 (PC-10): duplicate `assign` and `closed` deliveries in `assign`-then-`closed`
/// order across bridge restarts produce one turn, one tree, one duplicate report per dropped
/// `assign` to its sender, one cleanup receipt, and allow a genuine later reassignment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_assign_then_closed_across_restart_runs_once_and_allows_reassignment() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let dir = h.work().join("w1/demo-467");

    let mut assign = note(Kind::Assign, "w1", 467, "[triage] Assign: demo#467 Fix dup");
    assign.sender = seat("triage");
    let closed = note(Kind::Closed, "w1", 467, "[claude] Closed: demo#467");

    // Bridge #1: initial assign succeeds; duplicate assign while held is dropped and reported once.
    let (tx, j) = h.start(&["w1"]);
    let a1 = h.bus.push("w1", assign.clone());
    eventually("initial assign acked", || h.bus.events(a1) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(dir.exists());
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(a1)
    );
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-467"].assign_done_seq,
        Some(a1)
    );

    let a2 = h.bus.push("w1", assign.clone());
    eventually("duplicate assign acked", || h.bus.events(a2) == [Ev::Ack]).await;
    // Redelivering the duplicate assign reports nothing a second time.
    h.bus.redeliver("w1", a2, assign.clone());
    eventually("duplicate assign redelivery acked", || {
        h.bus.events(a2) == [Ev::Ack, Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1, "no second turn while held");
    let drops_a2: Vec<_> = h
        .bus
        .sent_containing(&format!("dropped duplicate `assign` (seq {a2})"))
        .into_iter()
        .collect();
    assert_eq!(drops_a2.len(), 1, "reported once to sender: {drops_a2:?}");
    assert_eq!(drops_a2[0].recipient.as_str(), "triage");
    stop(tx, j).await;

    // Bridge #2 (restart between assign and closed): redelivered a1 (lost ack) and a new
    // duplicate assign before closed are both dropped without a second turn; closed ends once.
    let (tx, j) = h.start(&["w1"]);
    h.bus.redeliver("w1", a1, assign.clone());
    eventually("redelivered completed assign acked", || {
        h.bus.events(a1) == [Ev::Ack, Ev::Ack]
    })
    .await;
    let a3 = h.bus.push("w1", assign.clone());
    eventually("post-restart duplicate assign acked", || {
        h.bus.events(a3) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1, "still one turn across restart");
    assert_eq!(
        h.bus
            .sent_containing(&format!("dropped duplicate `assign` (seq {a1})"))
            .len(),
        1
    );
    assert_eq!(
        h.bus
            .sent_containing(&format!("dropped duplicate `assign` (seq {a3})"))
            .len(),
        1
    );

    let c1 = h.bus.push("w1", closed.clone());
    eventually("closed acked", || h.bus.events(c1) == [Ev::Ack]).await;
    assert!(!dir.exists(), "tree removed on closed");
    assert!(!h.bus.trees().contains_key("build-1.w1.demo-467"));
    assert_eq!(h.bus.ended("w1", "demo", 467), Some(c1));
    assert_eq!(
        h.bus.sent_containing("Cleanup: demo#467").len(),
        1,
        "one cleanup receipt"
    );

    // Duplicate delivery of closed and a second closed note are idempotent.
    h.bus.redeliver("w1", c1, closed.clone());
    eventually("redelivered closed acked", || {
        h.bus.events(c1) == [Ev::Ack, Ev::Ack]
    })
    .await;
    let c2 = h.bus.push("w1", closed);
    eventually("second closed acked", || h.bus.events(c2) == [Ev::Ack]).await;
    assert_eq!(
        h.bus.sent_containing("Cleanup: demo#467").len(),
        1,
        "still one cleanup receipt"
    );
    stop(tx, j).await;

    // Bridge #3 (restart after closed): older assign stays dropped with no extra report,
    // and a genuinely later reassignment starts a fresh turn and tree.
    let (tx, j) = h.start(&["w1"]);
    h.bus.redeliver("w1", a1, assign.clone());
    eventually("stale assign acked after restart", || {
        h.bus.events(a1).len() == 3
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1, "no turn for stale assign");
    assert!(!dir.exists(), "no tree for stale assign");
    assert_eq!(
        h.bus
            .sent_containing(&format!("dropped duplicate `assign` (seq {a1})"))
            .len(),
        1,
        "not reported a second time across restart"
    );

    let a4 = h.bus.push("w1", assign);
    eventually("genuine reassignment runs", || {
        h.bus.events(a4) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 2, "genuine reassignment ran");
    assert!(dir.exists(), "fresh tree created");
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(a4));
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(a4)
    );
    stop(tx, j).await;
}

/// hgl-ai#467 (PC-10): `closed` arrives BEFORE an older `assign`, with a bridge restart in
/// between: zero turns and zero trees for the older `assign`, reported once to its sender,
/// and a genuine later reassignment still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_before_older_assign_across_restart_runs_no_turn_and_allows_reassignment() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let dir = h.work().join("w1/demo-468");

    let mut assign = note(Kind::Assign, "w1", 468, "[triage] Assign: demo#468 Order");
    assign.sender = seat("triage");
    // Assign gets the lower stream sequence, but closed is delivered first.
    let a1 = h.bus.push("nobody", assign.clone());
    let closed = note(Kind::Closed, "w1", 468, "[claude] Closed: demo#468");

    let (tx, j) = h.start(&["w1"]);
    let c1 = h.bus.push("w1", closed.clone());
    eventually("closed acked first", || h.bus.events(c1) == [Ev::Ack]).await;
    assert_eq!(h.bus.ended("w1", "demo", 468), Some(c1));
    assert!(!dir.exists());
    assert!(h.calls("codex").is_empty());
    // Duplicate delivery of closed before restart.
    h.bus.redeliver("w1", c1, closed);
    eventually("closed redelivery acked", || {
        h.bus.events(c1) == [Ev::Ack, Ev::Ack]
    })
    .await;
    stop(tx, j).await;

    // Bridge #2 (restart between closed and older assign): older assign is dropped without a
    // turn or tree and reported once to sender; genuine later reassignment runs.
    let (tx, j) = h.start(&["w1"]);
    h.bus.redeliver("w1", a1, assign.clone());
    eventually("older assign dropped", || h.bus.events(a1) == [Ev::Ack]).await;
    h.bus.redeliver("w1", a1, assign.clone());
    eventually("older assign redelivery dropped", || {
        h.bus.events(a1) == [Ev::Ack, Ev::Ack]
    })
    .await;
    assert!(h.calls("codex").is_empty(), "no turn for older assign");
    assert!(!dir.exists(), "no tree for older assign");
    let drops = h
        .bus
        .sent_containing(&format!("dropped duplicate `assign` (seq {a1})"));
    assert_eq!(drops.len(), 1, "reported once: {drops:?}");
    assert_eq!(drops[0].recipient.as_str(), "triage");
    assert!(
        drops[0].body.contains(&format!("end at seq {c1}")),
        "{}",
        drops[0].body
    );

    let a2 = h.bus.push("w1", assign);
    eventually("later reassignment acked", || h.bus.events(a2) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1, "reassignment ran once");
    assert!(dir.exists());
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(a2));
    stop(tx, j).await;
}

/// hgl-ai#467: a duplicate `assign` arriving while the first is running or queued is dropped
/// immediately without starting a second turn; an unfinished `assign` interrupted before
/// clean completion still retries, unless `closed` arrives across the restart first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_assign_while_active_or_queued_and_midturn_restart_with_closed() {
    let h = harness();
    let gate = h.calls.join("go");
    h.script(
        "codex",
        &format!(
            "case \"$(pwd)\" in *demo-469*) while [ ! -e '{g}' ]; do sleep 0.05; done;; esac\ncat '{f}'",
            g = gate.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a1 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 469, "[claude] Assign: demo#469 Active"),
    );
    eventually("active turn started", || h.calls("codex").len() == 1).await;

    // Duplicate assign while turn is running.
    let dup_running = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 469, "[claude] Assign: demo#469 Dup"),
    );
    eventually("running duplicate acked", || {
        h.bus.events(dup_running) == [Ev::Ack]
    })
    .await;

    // Two assigns for a second issue queued while w1 is busy: second is dropped immediately.
    let q1 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 470, "[claude] Assign: demo#470 First"),
    );
    let q2 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 470, "[claude] Assign: demo#470 Second"),
    );
    eventually("queued duplicate acked", || h.bus.events(q2) == [Ev::Ack]).await;
    assert_eq!(
        h.bus
            .sent_containing(&format!("dropped duplicate `assign` (seq {dup_running})"))
            .len(),
        1
    );
    assert_eq!(
        h.bus
            .sent_containing(&format!("dropped duplicate `assign` (seq {q2})"))
            .len(),
        1
    );

    // Release demo#469: demo#469 finishes once, demo#470 runs once.
    std::fs::write(&gate, "").unwrap();
    eventually("both tasks finish", || {
        h.bus.events(a1) == [Ev::Ack] && h.bus.events(q1) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 2, "one turn per issue");
    stop(tx, j).await;

    // Mid-turn shutdown on demo#471 -> tree exists with assign_done_seq == None.
    // Restart + closed before redelivery removes tree and drops the redelivered assign.
    let gate2 = h.calls.join("go2");
    let pid = h.calls.join("pid471");
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" -eq 3 ]; then echo $$ > '{p}.new' && mv '{p}.new' '{p}'; while [ ! -e '{g}' ]; do sleep 0.05; done; fi\ncat '{f}'",
            p = pid.display(),
            g = gate2.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let assign_471 = note(Kind::Assign, "w1", 471, "[claude] Assign: demo#471 Mid");
    let a471 = h.bus.push("w1", assign_471.clone());
    eventually("471 running", || pid.exists()).await;
    let dir471 = h.work().join("w1/demo-471");
    assert_eq!(
        hgl_ai_tree::read_task(&dir471).unwrap().assign_done_seq,
        None
    );
    // Stop bridge mid-turn: a471 is naked, not acked.
    stop(tx, j).await;
    assert!(dir471.exists());

    // Push closed before restart (so closed arrives while a471 is awaiting redelivery).
    let c471 = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 471, "[claude] Closed: demo#471"),
    );
    let (tx, j) = h.start(&["w1"]);
    eventually("closed removes mid-turn tree", || {
        h.bus.events(c471) == [Ev::Ack] && !dir471.exists()
    })
    .await;
    // Redelivering a471 now must drop without running a second turn.
    h.bus.redeliver("w1", a471, assign_471.clone());
    eventually("redelivered a471 dropped", || {
        h.bus.events(a471).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(h.calls("codex").len(), 3, "no second turn for 471");
    assert!(!dir471.exists());
    // Genuine later reassignment runs.
    let a471_new = h.bus.push("w1", assign_471);
    eventually("471 reassigned", || h.bus.events(a471_new) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 4);
    assert!(dir471.exists());
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discarded_assign_replayed_first_cannot_displace_the_queued_winner() {
    let mut h = harness();
    // Replay the two deliveries explicitly in reverse order after shutdown.
    h.opts.nak_delay = Duration::from_secs(3600);
    let (started, _gate) = h.gate_first_turn();
    let (tx, j) = h.start(&["w1"]);
    h.bus.push("w1", note(Kind::Assign, "w1", 469, "busy"));
    assert_eq!(started.next().await, "ready");
    let a = note(Kind::Assign, "w1", 470, "winning instructions");
    let mut b = note(Kind::Assign, "w1", 470, "discarded instructions");
    b.sender = seat("triage");
    h.bus.fail_ack(40, 1);
    h.bus.deliver_in_stream("w1", 10, 39, 1, a.clone());
    h.bus.deliver_in_stream("w1", 10, 40, 1, b.clone());
    h.bus
        .wait_until(|| h.bus.last_ack_attempt(40) == Some(1))
        .await;
    assert!(h.bus.events(40).is_empty());
    assert!(h.bus.admitted(39));
    stop(tx, j).await;

    h.bus.deliver_in_stream("w1", 10, 40, 2, b);
    h.bus.deliver_in_stream("w1", 10, 39, 2, a);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("both settled", || {
            [39, 40]
                .iter()
                .all(|seq| h.bus.events(*seq).contains(&Ev::Ack))
        })
        .await;
    stop(tx, j).await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 2);
    assert!(calls[1].stdin.contains("winning instructions"));
    assert!(!calls[1].stdin.contains("discarded instructions"));
    let reports = h.bus.sent_containing("dropped duplicate");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].recipient, seat("triage"));
    assert!(reports[0].body.contains("seq 40"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_stream_reuses_a_discard_sequence_for_a_different_sender() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    for (stream, issue, sender, count) in [(10, 470, "claude", 1), (20, 471, "triage", 2)] {
        let mut dup = note(Kind::Assign, "w1", issue, "duplicate");
        dup.sender = seat(sender);
        h.bus.deliver_in_stream(
            "w1",
            stream,
            39,
            1,
            note(Kind::Assign, "w1", issue, "winner"),
        );
        h.bus.deliver_in_stream("w1", stream, 40, 1, dup.clone());
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .until("winner and duplicate settled", || {
                [39, 40].iter().all(|s| h.bus.events(*s).len() == count)
            })
            .await;
        if stream == 20 {
            h.bus.expire_dup_window();
            h.bus.deliver_in_stream("w1", stream, 40, 2, dup);
            h.bus
                .until("replay settled", || h.bus.events(40).len() == 3)
                .await;
        }
        stop(tx, j).await;
    }
    let reports = h.bus.sent_containing("dropped duplicate");
    assert_eq!(
        reports
            .iter()
            .map(|n| (n.issue, n.recipient.as_str()))
            .collect::<Vec<_>>(),
        [(470, "claude"), (471, "triage")]
    );
    assert_eq!(h.calls("codex").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn discard_ids_distinguish_the_same_sender_task_and_sequence_after_stream_replacement() {
    let h = harness();
    legacy_checkout(&h);
    let dup = note(Kind::Assign, "w1", 90, "duplicate");
    for (stream, count) in [(10, 1), (20, 2)] {
        h.bus.deliver_in_stream("w1", stream, 45, 1, dup.clone());
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .until("discard acknowledged", || h.bus.events(45).len() == count)
            .await;
        if stream == 20 {
            h.bus.expire_dup_window();
            h.bus.deliver_in_stream("w1", stream, 45, 2, dup.clone());
            h.bus
                .until("duplicate replay acknowledged", || {
                    h.bus.events(45).len() == 3
                })
                .await;
        }
        stop_after_fetch(tx, j).await;
    }
    let ids: Vec<_> = h
        .bus
        .sent_id_calls()
        .into_iter()
        .filter(|(_, n)| n.body.contains("dropped duplicate"))
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        ids,
        [
            "assign-drop/w1/demo/90/45/10",
            "assign-drop/w1/demo/90/45/20"
        ]
    );
    assert_eq!(h.bus.sent_containing("dropped duplicate").len(), 2);
    assert!(h.calls("codex").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retained_discard_survives_handover_or_an_unwritable_local_log() {
    for moved in [true, false] {
        let h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let assign = note(Kind::Assign, "w1", 472, "first");
        let a = h.bus.push("w1", assign.clone());
        assert_eq!(h.bus.wait_settled(a).await, [Ev::Ack]);
        assert!(h.bus.trees().contains_key("build-1.w1.demo-472"));
        if !moved {
            std::fs::create_dir_all(h.root.join("data/bridge/assign-drops/w1.json.tmp")).unwrap();
        }
        h.bus.fail_ack(40, 1);
        h.bus.deliver_in_stream("w1", 10, 40, 1, assign.clone());
        h.bus
            .wait_until(|| h.bus.last_ack_attempt(40) == Some(1))
            .await;
        stop(tx, j).await;
        h.bus.expire_dup_window();
        let cfg = if moved {
            h.other_host("build-2")
        } else {
            h.cfg.clone()
        };
        h.bus.deliver_in_stream("w1", 10, 40, 2, assign);
        let (tx, j) = h.start_with(&cfg, &["w1"]);
        assert_eq!(h.bus.wait_settled(40).await, [Ev::Ack]);
        stop(tx, j).await;
        assert_eq!(h.bus.sent_containing("dropped duplicate").len(), 1);
        assert_eq!(h.calls("codex").len(), 1);
    }
}

/// hgl-ai#467: a seat moved to another host sees its live tree in `HGL_TREES` and drops a
/// duplicate `assign` without creating a second tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_assign_on_another_host_is_dropped_via_tree_registry() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let assign = note(Kind::Assign, "w1", 472, "[claude] Assign: demo#472 Moved");

    let (tx, j) = h.start(&["w1"]);
    let a1 = h.bus.push("w1", assign.clone());
    eventually("a1 acked", || h.bus.events(a1) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);
    stop(tx, j).await;

    // Move w1 to build-2 (no local tree under build-2/work/w1/demo-472).
    let b = h.other_host("build-2");
    let (tx, j) = h.start_with(&b, &["w1"]);
    let a2 = h.bus.push("w1", assign);
    eventually("a2 dropped on build-2", || h.bus.events(a2) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1, "no second turn on build-2");
    assert!(
        !h.root.join("build-2/work/w1/demo-472").exists(),
        "no second tree on build-2"
    );
    assert_eq!(
        h.bus
            .sent_containing(&format!("dropped duplicate `assign` (seq {a2})"))
            .len(),
        1
    );
    stop(tx, j).await;
}

/// The cleanup file's entry for `issue`, as the retry reads it (hgl-ai#872).
fn owed(h: &H, issue: u64) -> Option<serde_json::Value> {
    let p = h.root.join("data/bridge/cleanup/w1.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
    v.get("owed")
        .unwrap_or(&v)
        .as_array()?
        .iter()
        .find(|o| o["issue"] == issue)
        .cloned()
}

fn push(h: &H, src: &std::path::Path, branch: &str) {
    h.git
        .run(
            src,
            [
                "push",
                "--quiet",
                "origin",
                &format!("HEAD:refs/heads/{branch}"),
            ],
        )
        .unwrap();
}

/// hgl-ai#872: with a registered tree and a cleanup retry pending, a cancelled release and a
/// reassignment to the same seat leave the next task notes — the assign, then the sendback
/// for its PR — running in the retained tree, with the checkout's uncommitted work untouched.
#[tokio::test(start_paused = true)]
async fn a_cancelled_release_runs_the_next_task_notes_in_the_retained_tree() {
    let mut h = harness();
    // The fetcher's idle round outlasts the cleanup retry, so the retry comes due while the
    // reassignment is delivered but its turn has not started.
    h.opts.fetch_wait = Duration::from_millis(600);
    h.opts.cleanup_retry = Duration::from_millis(150);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            88,
            "[claude] Assign: demo#88 Eighty-eight",
        ),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-88");
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
    let pushed = commit(&h.git, &src, "work.txt", "pushed\n", "w1's work");
    push(&h, &src, &branch);
    std::fs::write(src.join("local.txt"), "uncommitted\n").unwrap();
    let created = hgl_ai_tree::read_task(&dir).unwrap().created_at.clone();

    // The release: the removal fails (a directory is in the record's way) and is owed.
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let l = h.bus.push("w1", landed_for(&h, "w1", 88, false));
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert_eq!(
        h.bus
            .sent_containing("Cleanup: demo#88 on build-1/w1")
            .len(),
        1
    );
    assert!(src.join(".git").exists(), "the checkout stays");
    paused_until("the retry owed the removal again", || {
        owed(&h, 88).is_some_and(|o| o["tries"].as_u64() >= Some(2))
    })
    .await;

    // The release is cancelled: the same task is assigned back to the same seat.
    std::fs::remove_dir_all(&obstruction).unwrap();
    let calls = h.calls("codex").len();
    let a2 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 88, "[claude] Assign: demo#88 Again"),
    );
    paused_until("reassigned", || h.bus.events(a2) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), calls + 1);
    assert_eq!(
        h.calls("codex").last().unwrap().cwd,
        src.display().to_string(),
        "the turn ran in the retained tree"
    );
    assert!(
        src.join("local.txt").exists(),
        "the checkout keeps its uncommitted work"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().created_at,
        created,
        "the retained tree, not a fresh one"
    );

    // The next task note: the sendback for its PR.
    let mut sb = note(
        Kind::Sendback,
        "w1",
        88,
        "[claude] Sendback: demo#88 findings",
    );
    sb.branch = Some(branch.clone());
    sb.head = Some(pushed.clone());
    let s = h.bus.push("w1", sb);
    paused_until("sendback acked", || h.bus.events(s) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), calls + 2);
    assert_eq!(
        h.calls("codex").last().unwrap().cwd,
        src.display().to_string(),
        "the sendback ran in the retained tree"
    );
    assert!(src.join("local.txt").exists());
    stop_paused(tx, j).await;
}

/// hgl-ai#872: the old cleanup retry replays after the reassignment was delivered but is
/// waiting for the hub (deferred): it retires without removing or unregistering the tree.
#[tokio::test(start_paused = true)]
async fn a_replayed_cleanup_retry_retires_while_the_reassignment_waits_for_the_hub() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(150);
    h.opts.hub_retry = Duration::from_millis(200);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            89,
            "[claude] Assign: demo#89 Eighty-nine",
        ),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-89");
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
    commit(&h.git, &src, "work.txt", "pushed\n", "w1's work");
    push(&h, &src, &branch);
    std::fs::write(src.join("local.txt"), "uncommitted\n").unwrap();
    let created = hgl_ai_tree::read_task(&dir).unwrap().created_at.clone();

    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let l = h.bus.push("w1", landed_for(&h, "w1", 89, false));
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    paused_until("the retry owed the removal again", || {
        owed(&h, 89).is_some_and(|o| o["tries"].as_u64() >= Some(2))
    })
    .await;
    std::fs::remove_dir_all(&obstruction).unwrap();

    // The reassignment arrives, but the hub cannot say whether the task ended: deferred.
    h.bus.ended_down(true, false);
    let a2 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 89, "[claude] Assign: demo#89 Again"),
    );
    paused_until("held while the hub cannot answer", || h.bus.progressed(a2)).await;
    assert!(h.bus.events(a2).is_empty(), "{:?}", h.bus.events(a2));
    h.bus.ended_down(false, false);

    // The retry replays with the reassignment delivered: it retires, the tree stays.
    paused_until("the owed removal retired", || owed(&h, 89).is_none()).await;
    assert!(
        src.join("local.txt").exists(),
        "the tree keeps its uncommitted work"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().created_at,
        created,
        "the retained tree, not a fresh one"
    );
    assert!(
        h.bus.trees().contains_key("build-1.w1.demo-89"),
        "still registered"
    );

    // The reassignment runs in the retained tree once the hub answers.
    paused_until("reassigned", || h.bus.events(a2) == [Ev::Ack]).await;
    assert_eq!(
        h.calls("codex").last().unwrap().cwd,
        src.display().to_string(),
        "the turn ran in the retained tree"
    );
    assert!(src.join("local.txt").exists());
    stop_paused(tx, j).await;
}

/// hgl-ai#872: a bridge restart replays the old cleanup retry with the reassignment still
/// undelivered: it waits for the inbox to hand over its notes, and the retained tree runs
/// the reassigned turn with its uncommitted work.
#[tokio::test(start_paused = true)]
async fn a_cleanup_retry_replayed_across_a_restart_keeps_the_reassigned_tree() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(150);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 90, "[claude] Assign: demo#90 Ninety"),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-90");
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
    commit(&h.git, &src, "work.txt", "pushed\n", "w1's work");
    push(&h, &src, &branch);
    std::fs::write(src.join("local.txt"), "uncommitted\n").unwrap();
    let created = hgl_ai_tree::read_task(&dir).unwrap().created_at.clone();

    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let l = h.bus.push("w1", landed_for(&h, "w1", 90, false));
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    paused_until("the retry owed the removal again", || {
        owed(&h, 90).is_some_and(|o| o["tries"].as_u64() >= Some(2))
    })
    .await;
    std::fs::remove_dir_all(&obstruction).unwrap();
    stop_paused(tx, j).await;

    // The release was cancelled and the task assigned back while the bridge was down.
    let a2 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 90, "[claude] Assign: demo#90 Again"),
    );
    let (tx, j) = h.start(&["w1"]);
    paused_until("reassigned", || h.bus.events(a2) == [Ev::Ack]).await;
    assert_eq!(
        h.calls("codex").last().unwrap().cwd,
        src.display().to_string(),
        "the turn ran in the retained tree"
    );
    assert!(
        src.join("local.txt").exists(),
        "the checkout keeps its uncommitted work"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().created_at,
        created,
        "the retained tree, not a fresh one"
    );
    assert!(
        h.bus.trees().contains_key("build-1.w1.demo-90"),
        "still registered"
    );
    paused_until("the owed removal retired", || owed(&h, 90).is_none()).await;
    stop_paused(tx, j).await;
}

fn legacy_checkout(h: &H) -> PathBuf {
    let created = trees_of(&h.cfg, h.git.clone())
        .create_for(
            &seat("w1"),
            &TaskKey {
                repo: "demo".into(),
                issue: 90,
            },
            &hgl_ai_tree::Create::Implement {
                title: "legacy".into(),
                base: None,
            },
            40,
            &|| None,
        )
        .unwrap();
    let mut file = created.file;
    assert_eq!(file.notes_stream, None);
    file.handoff_seq = Some(40);
    file.assign_seq = Some(40);
    hgl_ai_tree::write_task(&created.dir, &file).unwrap();
    created.dir
}

fn obstruct_landing(h: &H) -> PathBuf {
    let dir = legacy_checkout(h);
    std::fs::create_dir_all(dir.join(hgl_ai_tree::REMOVING_FILE).join("x")).unwrap();
    h.bus
        .deliver_in_stream("w1", 10, 42, 1, landed_for(h, "w1", 90, false));
    dir
}

// A following, absent task provides an event at the end of the retry pass.
async fn run_cleanup_pass(h: &H, issue: u64) {
    let path = h.root.join("data/bridge/cleanup/w1.json");
    let mut journal: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    journal.push(
        serde_json::json!({"repo":"demo", "issue":issue, "review":false, "end":42, "tries":1}),
    );
    std::fs::write(path, serde_json::to_vec(&journal).unwrap()).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| {
            !h.bus
                .sent_containing(&format!("Cleanup: demo#{issue}"))
                .is_empty()
        })
        .await;
    stop_after_fetch(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn deferred_discard_lookup_cannot_retire_a_cleanup_retry() {
    let mut h = harness();
    h.opts.nak_delay = Duration::from_secs(3600);
    let dir = legacy_checkout(&h);
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let dup = note(Kind::Assign, "w1", 90, "duplicate");
    h.bus.fail_ack(45, 1);
    h.bus.deliver_in_stream("w1", 10, 45, 1, dup.clone());
    h.bus
        .deliver_in_stream("w1", 10, 42, 2, landed_for(&h, "w1", 90, false));
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert_eq!(h.bus.sent_containing("dropped duplicate").len(), 1);
    assert!(owed(&h, 90).is_some());
    std::fs::remove_dir_all(obstruction).unwrap();
    h.bus.set_discard_reads_down(true);
    h.bus.deliver_in_stream("w1", 10, 45, 2, dup.clone());
    run_cleanup_pass(&h, 91).await;
    assert!(dir.exists() && owed(&h, 90).is_some());
    h.bus.set_discard_reads_down(false);
    h.bus.deliver_in_stream("w1", 10, 45, 3, dup);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| {
            h.bus.events(45).contains(&Ev::Ack)
                && !h.bus.sent_containing("removed demo-90").is_empty()
        })
        .await;
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    assert!(h.calls("codex").is_empty());
    assert_eq!(h.bus.sent_containing("dropped duplicate").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn cleanup_retry_accepts_only_repair_of_the_admitted_assignment() {
    for completion in [39, 40] {
        let h = harness();
        let dir = obstruct_landing(&h);
        let mut file = hgl_ai_tree::read_task(&dir).unwrap();
        file.created_stream = Some(10);
        file.notes_stream = Some(10);
        hgl_ai_tree::write_task(&dir, &file).unwrap();
        let (tx, j) = h.start(&["w1"]);
        assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
        stop_after_fetch(tx, j).await;
        std::fs::remove_dir_all(dir.join(hgl_ai_tree::REMOVING_FILE)).unwrap();
        file.assign_done_stream = Some(10);
        file.assign_done_seq = Some(completion);
        hgl_ai_tree::write_task(&dir, &file).unwrap();
        run_cleanup_pass(&h, 91).await;
        assert_eq!(dir.exists(), completion != 40);
        assert_eq!(
            h.bus.sent_containing("removed demo-90").len(),
            usize::from(completion == 40)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn moved_seat_reports_both_hosts_local_cleanup_results() {
    let h = harness();
    let other = h.other_host("build-2");
    let mut review = hgl_ai_tree::read_task(&legacy_checkout(&h)).unwrap();
    review.issue = 95;
    review.review = true;
    review.branch = None;
    for (cfg, delivery) in [(&other, 1), (&h.cfg, 2)] {
        let dir = cfg.work_root().unwrap().join("w1/demo-95-review");
        std::fs::create_dir_all(&dir).unwrap();
        review.head = Some(delivery.to_string().repeat(40));
        hgl_ai_tree::write_task(&dir, &review).unwrap();
        h.bus.ended_down(false, delivery == 1);
        h.bus.deliver_in_stream(
            "w1",
            10,
            42,
            delivery,
            note(Kind::Closed, "w1", 95, "closed"),
        );
        let (tx, j) = h.start_with(cfg, &["w1"]);
        if delivery == 1 {
            h.bus.until("end deferred", || h.bus.progressed(42)).await;
        } else {
            h.bus
                .until("end settled", || h.bus.events(42).contains(&Ev::Ack))
                .await;
        }
        stop_after_fetch(tx, j).await;
        assert!(!dir.exists());
    }
    assert_eq!(h.bus.sent_containing("removed demo-95-review").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn moved_seat_distinguishes_local_recovery_reports() {
    let h = harness();
    for (cfg, last) in [(&h.cfg, 97), (&h.other_host("build-2"), 98)] {
        let path = PathBuf::from(&cfg.paths.data_dir).join("bridge/cleanup/w1.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let entries = [96, last].map(|issue| {
            serde_json::json!({
                "repo":"demo","issue":issue,"review":true,"end":42,"end_stream":10,"tries":1
            })
        });
        std::fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
        let (tx, j) = h.start_with(cfg, &["w1"]);
        h.bus
            .wait_until(|| {
                !h.bus
                    .sent_containing(&format!("Cleanup: demo#{last}"))
                    .is_empty()
            })
            .await;
        stop_after_fetch(tx, j).await;
        assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
    }
    assert_eq!(h.bus.sent_containing("Cleanup: demo#96").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn failed_deregistration_preserves_local_salvage_across_restart() {
    let h = harness();
    let dir = legacy_checkout(&h);
    std::fs::write(dir.join("src/uncommitted"), "keep").unwrap();
    h.bus.set_tree_del_down(true);
    h.bus
        .deliver_in_stream("w1", 10, 42, 1, landed_for(&h, "w1", 90, false));
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    h.bus.set_tree_del_down(false);
    run_cleanup_pass(&h, 91).await;
    let reports = h.bus.sent_containing("Cleanup: demo#90");
    assert_eq!(reports.len(), 2);
    assert!(reports[0].body.contains("removed demo-90"));
    for report in reports {
        assert!(
            report.body.contains("salvage: salvage/") && report.body.contains(".patch"),
            "{}",
            report.body
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_unwritable_cleanup_journal_leaves_the_end_for_redelivery() {
    for blocked in [false, true] {
        let h = harness();
        let dir = if blocked {
            obstruct_landing(&h)
        } else {
            let dir = legacy_checkout(&h);
            h.bus
                .deliver_in_stream("w1", 10, 42, 1, landed_for(&h, "w1", 90, false));
            dir
        };
        let tmp = h.root.join("data/bridge/cleanup/w1.json.tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .until("held or acknowledged", || {
                h.bus.progressed(42) || !h.bus.events(42).is_empty()
            })
            .await;
        assert!(h.bus.events(42).is_empty());
        assert_eq!(h.bus.ended("w1", "demo", 90), None);
        assert!(h.bus.sent_containing("Cleanup: demo#90").is_empty());
        stop_after_fetch(tx, j).await;

        assert!(dir.join("src/.git").exists());
        std::fs::remove_dir(&tmp).unwrap();
        if blocked {
            std::fs::remove_dir_all(dir.join(hgl_ai_tree::REMOVING_FILE)).unwrap();
        }
        // Shutdown returned the original delivery to the scripted broker.
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .until("original end settled", || {
                h.bus.events(42).contains(&Ev::Ack)
            })
            .await;
        stop_after_fetch(tx, j).await;
        assert!(!dir.exists());
        assert_eq!(h.bus.ended("w1", "demo", 90), Some(42));
        assert_eq!(h.bus.sent_containing("removed demo-90").len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn replay_recovers_a_landing_interrupted_after_removal() {
    let h = harness();
    let mut end = note(Kind::Landed, "w1", 90, "landed");
    end.branch = Some("codex/q90-legacy".into());
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"[{"repo":"demo","issue":90,"review":false,"end":42,"end_stream":10,"expected":"codex/q90-legacy","error":"interrupted before the result was recorded","tries":0}]"#).unwrap();
    for delivery in [2, 3] {
        h.bus.expire_dup_window();
        h.bus.deliver_in_stream("w1", 10, 42, delivery, end.clone());
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .until("landing acknowledged", || {
                h.bus.events(42).len() == delivery as usize - 1
            })
            .await;
        stop_after_fetch(tx, j).await;
        assert_eq!(h.bus.sent_containing("Cleanup: demo#90").len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[]");
    }
}

#[tokio::test(start_paused = true)]
async fn closed_retry_finishes_scratch_but_keeps_an_unreadable_checkout() {
    let h = harness();
    let live = legacy_checkout(&h);
    std::fs::write(live.join("task.json"), "broken").unwrap();
    let partial = h.work().join("w1/demo-91");
    std::fs::create_dir_all(partial.join("scratch")).unwrap();
    std::fs::write(partial.join("scratch/file"), "scratch").unwrap();
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let scoped = h.work().join("w1/demo-93");
    std::fs::create_dir_all(&scoped).unwrap();
    let dangling = h.work().join("w1/demo-94");
    std::os::unix::fs::symlink("missing", &dangling).unwrap();
    let mut entries = [90, 91, 93, 94, 92].map(|issue| {
        serde_json::json!({
            "repo":"demo","issue":issue,"review":false,"end":issue,"error":"rmdir failed","tries":1
        })
    });
    entries[2]["expected"] = "branch-a".into();
    std::fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("Cleanup: demo#92").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    assert!(live.join("src/.git").exists());
    assert!(owed(&h, 90).is_some());
    assert!(owed(&h, 94).is_some());
    assert!(h.bus.sent_containing("Cleanup: demo#94").is_empty());
    assert!(!partial.exists());
    assert!(!scoped.exists());
    assert_eq!(h.bus.sent_containing("Cleanup: demo#93").len(), 1);
    assert!(owed(&h, 91).is_none());
    assert_eq!(h.bus.sent_containing("Cleanup: demo#91").len(), 1);
}

// The first two legacy retries share an end. Neither entry is large
// enough to store a detailed receipt in place. The last one fills the file.
pub(super) fn full_cleanup_journal(path: &std::path::Path) {
    let mut entries = [91,92,93].map(|issue| serde_json::json!({"repo":"demo","issue":issue,"review":false,"end":40,"error":"x","tries":1}));
    fill_cleanup_scope(path, &mut entries);
}

fn fill_cleanup_scope(path: &std::path::Path, entries: &mut [serde_json::Value]) {
    entries.last_mut().unwrap()["expected"] = "".into();
    let free = (16 << 20) - serde_json::to_vec(entries).unwrap().len();
    entries.last_mut().unwrap()["expected"] = "x".repeat(free).into();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec(&entries).unwrap()).unwrap();
    assert_eq!(std::fs::metadata(path).unwrap().len(), 16 << 20);
}

#[tokio::test(start_paused = true)]
async fn a_full_cleanup_journal_drains_each_task_with_the_same_legacy_end() {
    let h = harness();
    let path = h.root.join("data/bridge/cleanup/w1.json");
    full_cleanup_journal(&path);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("Cleanup: demo#93").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    for issue in [91, 92, 93] {
        assert_eq!(
            h.bus
                .sent_containing(&format!("Cleanup: demo#{issue}"))
                .len(),
            1
        );
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

#[tokio::test(start_paused = true)]
async fn a_full_legacy_journal_binds_the_generation_before_removing_a_live_checkout() {
    let h = harness();
    let dir = legacy_checkout(&h);
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut journal = serde_json::json!([{
        "repo":"demo","issue":90,"review":false,"end":42,"error":"","tries":1,
        "expected":hgl_ai_tree::read_task(&dir).unwrap().branch
    }]);
    let free = (16 << 20) - serde_json::to_vec(&journal).unwrap().len();
    journal[0]["error"] = "x".repeat(free).into();
    std::fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("removed demo-90").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

fn pending_worker_failure(h: &H, dir: &Path, full: bool) -> PathBuf {
    let file = hgl_ai_tree::read_task(dir).unwrap();
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut entries = vec![serde_json::json!({
        "repo":"demo","issue":90,"review":false,"end":42,"end_stream":10,
        "failure":"Retry","tries":1,"error":"x".repeat(100)
    })];
    if full {
        entries
            .push(serde_json::json!({"repo":"demo","issue":91,"review":false,"end":40,"tries":1}));
        fill_cleanup_scope(&path, &mut entries);
    }
    // Generation proof has a separate allowance above the full payload.
    entries[0]["generation"] = serde_json::json!({
        "created_at":file.created_at,"seq":40,"handoff_seq":40,"assign_seq":40,
        "created_stream":null,"notes_stream":null
    });
    std::fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
    path
}

async fn restart_for_reports(h: &H, count: usize, ready: impl Fn() -> bool) -> Vec<Note> {
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| ready() && h.bus.sent_containing("Cleanup: demo#90").len() >= count)
        .await;
    stop_after_fetch(tx, j).await;
    let reports = h.bus.sent_containing("Cleanup: demo#90");
    assert_eq!(reports.len(), count);
    reports
}

async fn check_superseded_failure(reject: bool) {
    let h = harness();
    let dir = legacy_checkout(&h);
    let path = pending_worker_failure(&h, &dir, false);
    if reject {
        h.bus.fail_sends(Kind::Done, u64::MAX);
    }
    let closed = note(Kind::Closed, "w1", 90, "closed");
    h.bus.deliver_in_stream("w1", 10, 43, 1, closed.clone());
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(43).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    if reject {
        assert!(h.bus.sent_containing("Cleanup: demo#90").is_empty());
        h.bus.fail_sends(Kind::Done, 0);
    } else {
        assert_eq!(h.bus.sent_containing("Cleanup: demo#90").len(), 2);
    }

    // Replay after broker dedup expires. The accepted reports must each
    // occur once, including when neither could be sent before restart.
    h.bus.expire_dup_window();
    h.bus.deliver_in_stream("w1", 10, 43, 2, closed);
    let reports = restart_for_reports(&h, 2, || h.bus.events(43).len() >= 2).await;
    assert_eq!(h.bus.events(43), [Ev::Ack, Ev::Ack]);
    assert!(
        reports[0].body.contains("tried again"),
        "{}",
        reports[0].body
    );
    assert!(reports[1].body.contains("removed demo-90"));
    let ids: Vec<_> = h
        .bus
        .sent_id_calls()
        .into_iter()
        .filter(|(_, n)| n.body.contains("Cleanup: demo#90"))
        .map(|(id, _)| id)
        .collect();
    let (failed, accepted) = ids.split_at(ids.len() - 2);
    let failure = "cleanup/w1/10/42/build-1/retry/false/demo/90/failed";
    assert_eq!(!failed.is_empty(), reject);
    assert!(failed.iter().all(|id| id == failure));
    assert_eq!(accepted, [failure, "cleanup/w1/10/43/build-1"]);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

#[tokio::test(start_paused = true)]
async fn superseded_failure_precedes_the_successful_end() {
    check_superseded_failure(false).await;
}

#[tokio::test(start_paused = true)]
async fn superseded_failure_precedes_success_after_rejection_and_restart() {
    check_superseded_failure(true).await;
}

#[tokio::test(start_paused = true)]
async fn mixed_cleanup_reports_follow_the_end_stream_and_sequence() {
    let h = harness();
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // The publication tail can already be in the successor stream.
    let journal = serde_json::json!({
        "receipts": [{
            "task":{"repo":"demo","issue":90}, "id":"cleanup/w1/10/100/build-1",
            "body":"[bridge] Cleanup: demo#90: detailed", "position":[20,50]
        }],
        "owed":[
            {"repo":"demo","issue":90,"review":false,"end_stream":10,"end":99,
             "failure":"Retry","error":"first","ok":true},
            {"repo":"demo","issue":90,"review":false,"end_stream":20,"end":1,
             "failure":"Retired","error":"last"}
        ]
    });
    std::fs::write(&path, journal.to_string()).unwrap();
    let reports = restart_for_reports(&h, 4, || true).await;
    for (report, expected) in reports
        .iter()
        .zip(["first", "removal complete", "detailed", "last"])
    {
        assert!(report.body.contains(expected), "{}", report.body);
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

#[tokio::test(start_paused = true)]
async fn a_successor_acking_closed_cannot_strand_the_original_hosts_retry() {
    let h = harness();
    let dir = legacy_checkout(&h);
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let sibling = h.work().join("w1/demo-91");
    std::fs::create_dir_all(sibling.join("src")).unwrap();
    let path = pending_worker_failure(&h, &dir, true);

    h.bus.fail_sends(Kind::Done, u64::MAX);
    let closed = note(Kind::Closed, "w1", 90, "closed");
    h.bus.deliver_in_stream("w1", 10, 43, 1, closed.clone());
    h.bus
        .deliver_in_stream("w1", 10, 44, 1, note(Kind::Closed, "w1", 92, "barrier"));
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(44).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert!(!h.bus.events(43).contains(&Ev::Ack));
    assert!(dir.exists());

    h.bus.deliver_in_stream("w1", 10, 43, 2, closed);
    let (tx, j) = h.start_with(&h.other_host("build-2"), &["w1"]);
    h.bus
        .until("successor settled end", || {
            h.bus.events(43).contains(&Ev::Ack)
        })
        .await;
    stop_after_fetch(tx, j).await;
    assert_eq!(h.bus.ended("w1", "demo", 90), Some(43));

    // The sibling's recovery signals the end of A's retry pass.
    std::fs::remove_dir_all(obstruction).unwrap();
    std::fs::remove_dir_all(sibling).unwrap();
    h.bus.fail_sends(Kind::Done, 0);
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("Cleanup: demo#91").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    assert_eq!(h.bus.sent_containing("Cleanup: demo#90").len(), 2);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

#[tokio::test(start_paused = true)]
async fn full_journal_reserves_proof_even_when_a_sibling_owns_the_space() {
    let h = harness();
    let dir = legacy_checkout(&h);
    let sibling = broken_review(&h);
    let path = h.root.join("data/bridge/cleanup/w1.json");
    let mut entries = [(90, false), (91, false), (90, true)].map(|(issue, review)| {
        serde_json::json!({
            "repo":"demo", "issue":issue, "review":review, "end":42, "tries":1, "error":"x"
        })
    });
    fill_cleanup_scope(&path, &mut entries);
    // Leave the bound checkout intact across a restart.
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("Cleanup: demo#91").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    let saved = owed(&h, 90).unwrap();
    assert_eq!(saved["generation"]["seq"], 40);
    std::fs::remove_dir_all(obstruction).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("Cleanup: demo#90").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    assert!(sibling.exists());
    let survivor = owed(&h, 90).unwrap();
    assert_eq!(survivor["review"], true);
    assert_eq!(survivor["expected"], entries[2]["expected"]);
    assert_eq!(survivor["error"], "x");
}

#[tokio::test(start_paused = true)]
async fn unreadable_end_targets_are_held_until_age_and_scope_can_be_verified() {
    for landed in [true, false] {
        let h = harness();
        let dir = legacy_checkout(&h);
        let marker = dir.join("task.json");
        let mut file = hgl_ai_tree::read_task(&dir).unwrap();
        let end = if landed {
            landed_for(&h, "w1", 90, false)
        } else {
            file.handoff_seq = Some(43);
            note(Kind::Closed, "w1", 90, "closed")
        };
        h.bus.deliver_in_stream("w1", 10, 42, 1, end);
        if landed {
            let tmp = h.root.join("data/bridge/cleanup/w1.json.tmp");
            std::fs::create_dir_all(&tmp).unwrap();
            let (tx, j) = h.start(&["w1"]);
            h.bus
                .until("intent deferred", || h.bus.progressed(42))
                .await;
            stop_after_fetch(tx, j).await;
            std::fs::remove_dir(tmp).unwrap();
        }
        std::fs::write(&marker, "unreadable").unwrap();
        let count = h.bus.progress_count(42);
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .until("deferred or settled", || {
                h.bus.progress_count(42) > count || h.bus.events(42).contains(&Ev::Ack)
            })
            .await;
        assert!(!h.bus.events(42).contains(&Ev::Ack));
        assert!(h.bus.ended("w1", "demo", 90).is_none());
        assert!(dir.join("src/.git").exists());
        hgl_ai_tree::write_task(&dir, &file).unwrap();
        h.bus
            .until("end settled", || h.bus.events(42).contains(&Ev::Ack))
            .await;
        stop_after_fetch(tx, j).await;
        assert_eq!(dir.exists(), !landed);
    }
}

async fn run_until_send_attempt(h: &H, text: &str) {
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| {
            h.bus
                .sent_id_calls()
                .iter()
                .any(|(_, n)| n.body.contains(text))
        })
        .await;
    stop_after_fetch(tx, j).await;
}

async fn interrupted_step(save: bool) -> String {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(300);
    let dir = legacy_checkout(&h);
    let file = hgl_ai_tree::read_task(&dir).unwrap();
    let path = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let intent = serde_json::json!([{
        "repo":"demo", "issue":90, "review":false, "end":42, "end_stream":10,
        "generation":file, "error":"interrupted before the result was recorded"
    }]);
    std::fs::write(&path, intent.to_string()).unwrap();
    let tmp = path.with_extension("json.tmp");
    if save {
        std::fs::create_dir(&tmp).unwrap();
    } else {
        std::fs::remove_dir_all(&dir).unwrap();
        h.bus.set_tree_del_down(true);
    }
    let (tx, j) = h.start(&["w1"]);
    if save {
        h.opts.local_removal_save_failed.notified().await;
        std::fs::remove_dir(tmp).unwrap();
    }
    h.bus
        .wait_until(|| !h.bus.sent_containing("will be tried again").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    h.bus.sent_containing("will be tried again")[0].body.clone()
}

#[tokio::test(start_paused = true)]
async fn an_absent_checkout_can_still_fail_deregistration() {
    let report = interrupted_step(false).await;
    assert!(report.contains("Deregistration failed"), "{report}");
}

#[tokio::test(start_paused = true)]
async fn a_failed_local_save_does_not_blame_deregistration() {
    let report = interrupted_step(true).await;
    assert!(
        report.contains("saving local removal") && !report.contains("Deregistration failed"),
        "{report}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_failure_is_reported_before_recovery() {
    for reject_through_removal in [true, false] {
        let h = harness();
        let dir = obstruct_landing(&h);
        let path = h.root.join("data/bridge/cleanup/w1.json");
        let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::json!([{
                "repo":"demo","issue":90,"review":false,"end":42,"end_stream":10,
                "expected":branch,"error":"interrupted before the result was recorded"
            }])
            .to_string(),
        )
        .unwrap();
        h.bus.fail_sends(
            Kind::Done,
            if reject_through_removal { u64::MAX } else { 1 },
        );
        run_until_send_attempt(&h, "will be tried again").await;
        assert!(owed(&h, 90).unwrap()["failure"].is_string());
        let first = h
            .bus
            .sent_id_calls()
            .into_iter()
            .find(|(_, n)| n.body.contains("will be tried again"))
            .unwrap()
            .1
            .body;
        std::fs::remove_dir_all(dir.join(hgl_ai_tree::REMOVING_FILE)).unwrap();
        if reject_through_removal {
            let (tx, j) = h.start(&["w1"]);
            // The send attempt following the durable recovery wakes this watch.
            h.bus
                .wait_until(|| owed(&h, 90).is_some_and(|o| o["ok"] == true))
                .await;
            stop_after_fetch(tx, j).await;
            assert!(!dir.exists());
            assert!(h.bus.sent_containing("Cleanup: demo#90").is_empty());
            h.bus.fail_sends(Kind::Done, 0);
        }
        let reports = restart_for_reports(&h, 2, || true).await;
        assert!(reports[0].body.contains("tried again"));
        assert_eq!(reports[0].body, first);
        assert!(reports[1].body.contains(if reject_through_removal {
            "removal complete for demo-90"
        } else {
            "removed demo-90"
        }));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
    }
}

#[tokio::test(start_paused = true)]
async fn failed_retry_save_holds_reassignment_through_redelivery() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let dir = obstruct_landing(&h);
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert_eq!(owed(&h, 90).unwrap()["tries"], 1);
    std::fs::remove_dir_all(dir.join(hgl_ai_tree::REMOVING_FILE)).unwrap();
    let tmp = h.root.join("data/bridge/cleanup/w1.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.opts.local_removal_save_failed.notified().await;
    assert!(!dir.exists());
    h.bus.deliver_in_stream(
        "w1",
        10,
        45,
        1,
        note(Kind::Assign, "w1", 90, "[codex] Assign: demo#90 Again"),
    );
    for _ in 0..2 {
        let before = h.bus.progress_count(45);
        h.bus
            .until("reassignment held or run", || {
                h.bus.progress_count(45) > before || h.bus.events(45).contains(&Ev::Ack)
            })
            .await;
        assert!(!dir.exists());
        assert!(!h.bus.events(45).contains(&Ev::Ack));
    }
    stop_after_fetch(tx, j).await;
    assert!(h.calls("codex").is_empty());
    assert!(owed(&h, 90).is_some());
    std::fs::remove_dir(tmp).unwrap();
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("reassignment settled", || {
            h.bus.events(45).contains(&Ev::Ack)
        })
        .await;
    stop_after_fetch(tx, j).await;
    assert_eq!(h.bus.sent_containing("Cleanup: demo#90").len(), 2);
    assert!(owed(&h, 90).is_none());
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(45));
}

fn broken_review(h: &H) -> PathBuf {
    let review = h.work().join("w1/demo-90-review");
    std::fs::create_dir_all(&review).unwrap();
    std::fs::write(review.join("task.json"), "broken").unwrap();
    review
}

async fn restart_for_cleanup(h: &H, text: &str, count: usize) -> Vec<Note> {
    restart_for_reports(h, count, || {
        h.bus.events(42).contains(&Ev::Ack) && !h.bus.sent_containing(text).is_empty()
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn queued_sendback_preserves_worker_removal_when_closed_defers_on_review() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let dir = legacy_checkout(&h);
    let review = broken_review(&h);
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
    let head = commit(&h.git, &src, "work.txt", "pushed\n", "ready");
    push(&h, &src, &branch);
    std::fs::write(src.join("uncommitted"), "preserve this change").unwrap();
    let mut sendback = note(
        Kind::Sendback,
        "w1",
        90,
        "[codex] Sendback: demo#90 findings",
    );
    sendback.branch = Some(branch);
    sendback.head = Some(head);
    h.bus.deliver_in_stream("w1", 10, 45, 1, sendback);
    h.bus
        .deliver_in_stream("w1", 10, 42, 2, note(Kind::Closed, "w1", 90, "closed"));
    h.bus.fail_sends(Kind::Done, u64::MAX);
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(45).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert!(!h.bus.events(42).contains(&Ev::Ack));
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(45));
    assert_eq!(owed(&h, 90).unwrap()["ok"], true);
    h.bus.fail_sends(Kind::Done, 0);
    std::fs::remove_dir_all(review).unwrap();
    let reports = restart_for_cleanup(&h, "Cleanup: demo#90", 1).await;
    let patch = reports[0]
        .body
        .split_once("salvage: ")
        .expect("worker salvage")
        .1;
    let patch = h.work().join(patch.trim_end().trim_end_matches('.'));
    assert!(
        std::fs::read_to_string(patch)
            .unwrap()
            .contains("preserve this change")
    );
    assert!(owed(&h, 90).is_none());
    assert!(dir.exists());
}

#[tokio::test(start_paused = true)]
async fn closed_keeps_worker_failure_when_review_read_defers_the_end() {
    let h = harness();
    let dir = legacy_checkout(&h);
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let review = broken_review(&h);
    let mut survivor = hgl_ai_tree::read_task(&dir).unwrap();
    survivor.review = true;
    survivor.handoff_seq = Some(43);
    h.bus
        .deliver_in_stream("w1", 10, 42, 1, note(Kind::Closed, "w1", 90, "closed"));
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .until("review deferred", || h.bus.progressed(42))
        .await;
    stop_after_fetch(tx, j).await;
    assert!(owed(&h, 90).unwrap()["tries"].as_u64().unwrap() >= 1);
    assert!(!h.bus.events(42).contains(&Ev::Ack));
    std::fs::remove_dir_all(obstruction).unwrap();
    hgl_ai_tree::write_task(&review, &survivor).unwrap();
    let reports = restart_for_cleanup(&h, "removed demo-90", 2).await;
    assert!(reports[0].body.contains("tried again"));
    assert!(reports[1].body.contains("removed demo-90"));
    assert!(review.join("task.json").is_file());
}

async fn land_with_surviving_review(
    h: &H,
    dir: &Path,
    stream: i128,
    end: u64,
) -> (hgl_ai_proto::TreeRecord, PathBuf) {
    use hgl_ai_bus::Registry;
    let file = hgl_ai_tree::read_task(dir).unwrap();
    let record = trees_of(&h.cfg, h.git.clone()).record(dir, &file, 0);
    h.bus.tree_put(&record).await.unwrap();
    // The unmatched review prevents a task-wide end from masking a stale assignment.
    let review = h.work().join("w1/demo-90-review");
    std::fs::create_dir_all(&review).unwrap();
    let mut survivor = file;
    survivor.review = true;
    survivor.head = Some("a".repeat(40));
    hgl_ai_tree::write_task(&review, &survivor).unwrap();
    h.bus.set_tree_del_down(true);
    h.bus
        .deliver_in_stream("w1", stream, end, 1, landed_for(h, "w1", 90, false));
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(end).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert_eq!(h.bus.ended("w1", "demo", 90), None);
    assert_eq!(owed(h, 90).unwrap()["tries"], 1);
    let registered = h.bus.trees()[&record.key()].clone();
    assert_eq!(registered.created_at, record.created_at);
    assert_eq!(registered.handoff_position(), record.handoff_position());
    h.bus.set_tree_del_down(false);
    (record, review)
}

#[tokio::test(start_paused = true)]
async fn missing_retry_reconciles_the_registration_before_reassignment() {
    use Registration::*;
    use hgl_ai_bus::Registry;
    #[derive(Clone, Copy, Debug)]
    enum Registration {
        Same,
        Remnant,
        Earlier,
        NewHandoff,
        NewCreation,
        ClearedAssign,
        ReusedStream,
        NewCompletion,
        EarlierCreationStamp,
        BothWritesLost,
        BeforeAssignField,
        LostCompletion,
        LostCompletionAndBothWrites,
        BeforeAssignFieldAndLostCompletion,
        ConflictingLegacyAssignment,
        ConflictingLegacyCompletion,
        DifferentLegacyHandoff,
        RegistryCompletion,
    }
    let mut skipped = Vec::new();
    for case in [
        Same,
        Remnant,
        Earlier,
        NewHandoff,
        NewCreation,
        ClearedAssign,
        ReusedStream,
        NewCompletion,
        RegistryCompletion,
        EarlierCreationStamp,
        BothWritesLost,
        BeforeAssignField,
        LostCompletion,
        LostCompletionAndBothWrites,
        BeforeAssignFieldAndLostCompletion,
        ConflictingLegacyAssignment,
        ConflictingLegacyCompletion,
        DifferentLegacyHandoff,
    ] {
        let h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let dir = legacy_checkout(&h);
        let mut file = hgl_ai_tree::read_task(&dir).unwrap();
        let (stream, end, assign) = if matches!(
            case,
            ReusedStream
                | NewCompletion
                | EarlierCreationStamp
                | BothWritesLost
                | BeforeAssignField
                | LostCompletionAndBothWrites
                | BeforeAssignFieldAndLostCompletion
                | ConflictingLegacyAssignment
                | ConflictingLegacyCompletion
                | DifferentLegacyHandoff
        ) {
            (20, 6, 7)
        } else {
            (10, 42, 45)
        };
        if stream == 20 || matches!(case, ClearedAssign | LostCompletion) {
            // The first stamped Sendback clears a completed legacy
            // assignment. Later handoffs carry the same completion.
            file.assign_done_seq = Some(40);
            file.assign_seq = file.unfinished_assign(Some(stream));
            file.notes_stream = Some(stream);
            file.created_stream = (stream == 20).then_some(10);
        }
        if matches!(case, RegistryCompletion) {
            file.notes_stream = Some(stream);
            file.created_stream = Some(stream);
        }
        file.handoff_seq = Some(end - 1);
        hgl_ai_tree::write_task(&dir, &file).unwrap();
        let (mut record, review) = land_with_surviving_review(&h, &dir, stream, end).await;
        assert!(!dir.exists());
        match case {
            Same | ReusedStream => {}
            Remnant => std::fs::create_dir(&dir).unwrap(),
            Earlier => record.handoff_seq = Some(40),
            NewHandoff => record.handoff_seq = Some(43),
            NewCreation => {
                record.notes_stream = Some(20);
                record.created_stream = Some(20);
            }
            ClearedAssign
            | BothWritesLost
            | BeforeAssignField
            | LostCompletion
            | LostCompletionAndBothWrites
            | BeforeAssignFieldAndLostCompletion
            | ConflictingLegacyAssignment
            | ConflictingLegacyCompletion
            | DifferentLegacyHandoff => {
                // Even the first stamped handoff may have missed tree_put.
                record.created_stream = None;
                record.notes_stream = None;
                record.handoff_seq = Some(if matches!(case, DifferentLegacyHandoff) {
                    44
                } else {
                    40
                });
                record.assign_seq = match case {
                    BeforeAssignField | BeforeAssignFieldAndLostCompletion => None,
                    ConflictingLegacyAssignment => Some(41),
                    _ => Some(40),
                };
                record.assign_done_seq = match case {
                    LostCompletion
                    | LostCompletionAndBothWrites
                    | BeforeAssignFieldAndLostCompletion => None,
                    ConflictingLegacyCompletion => Some(41),
                    _ => Some(40),
                };
            }
            EarlierCreationStamp => {
                record.created_stream = None;
                record.notes_stream = Some(10);
                record.handoff_seq = Some(41);
            }
            RegistryCompletion => {
                record.assign_done_stream = Some(stream);
                record.assign_done_seq = Some(40);
            }
            NewCompletion => {
                record.assign_done_stream = Some(20);
                record.assign_done_seq = Some(4);
            }
        }
        h.bus.tree_put(&record).await.unwrap();
        h.bus.deliver_in_stream(
            "w1",
            stream,
            assign,
            1,
            note(Kind::Assign, "w1", 90, "[codex] Assign: demo#90 Again"),
        );
        let (tx, j) = h.start(&["w1"]);
        assert_eq!(h.bus.wait_settled(assign).await, [Ev::Ack]);
        stop_after_fetch(tx, j).await;
        assert_eq!(h.bus.sent_containing("Cleanup: demo#90").len(), 2);
        assert!(owed(&h, 90).is_none());
        assert!(review.exists());
        if matches!(
            case,
            NewCreation
                | NewHandoff
                | NewCompletion
                | DifferentLegacyHandoff
                | ConflictingLegacyAssignment
                | ConflictingLegacyCompletion
        ) {
            assert_eq!(h.bus.trees()[&record.key()], record);
            assert!(h.calls("codex").is_empty());
        } else if h.calls("codex").is_empty() {
            skipped.push(case);
        } else {
            assert_eq!(h.calls("codex").len(), 1);
            assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(assign));
        }
    }
    assert!(skipped.is_empty(), "reassignments dropped for {skipped:?}");
}

#[tokio::test(start_paused = true)]
async fn returning_host_reconciles_removed_generations_while_successor_serves() {
    use hgl_ai_bus::Registry;
    #[derive(Clone, Copy, PartialEq)]
    enum Worker {
        Removed,
        Replacement,
        Live,
        FailedSave,
        FailedSaveReplacement,
        Remnant,
        RemnantLanded,
        Nonempty,
        Uncertain,
    }
    use Worker::*;
    for worker in [
        Remnant,
        RemnantLanded,
        Nonempty,
        FailedSave,
        FailedSaveReplacement,
        Uncertain,
        Removed,
        Replacement,
        Live,
    ] {
        let h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let dir = legacy_checkout(&h);
        let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
        let remnant = matches!(worker, Remnant | RemnantLanded);
        let retry = remnant
            || matches!(
                worker,
                FailedSave | FailedSaveReplacement | Nonempty | Uncertain
            );
        if retry || worker == Live {
            std::fs::create_dir_all(obstruction.join("x")).unwrap();
        }
        h.bus.fail_sends(Kind::Done, u64::MAX);
        let (mut record, review) = land_with_surviving_review(&h, &dir, 10, 42).await;
        if retry || worker == Live {
            std::fs::remove_dir_all(obstruction).unwrap();
        }
        if retry {
            // The directory disappears, but only the generation-bound
            // intent survives the failed result save and restart.
            let tmp = h.root.join("data/bridge/cleanup/w1.json.tmp");
            std::fs::create_dir(&tmp).unwrap();
            let (tx, j) = h.start(&["w1"]);
            h.opts.local_removal_save_failed.notified().await;
            stop_after_fetch(tx, j).await;
            std::fs::remove_dir(tmp).unwrap();
            let saved = owed(&h, 90).unwrap();
            assert!(saved["generation"].is_object() && saved["local"].is_null());
            assert!(!dir.exists());
        }
        if remnant || worker == Nonempty {
            std::fs::create_dir(&dir).unwrap();
            if worker == Nonempty {
                std::fs::write(dir.join("preserve"), "keep").unwrap();
            }
        }
        if worker == Uncertain {
            std::os::unix::fs::symlink("missing", &dir).unwrap();
        }
        if matches!(worker, Replacement | FailedSaveReplacement) {
            record.handoff_seq = Some(44);
            h.bus.tree_put(&record).await.unwrap();
        }

        // B serves deliveries throughout A's return. A's pending failure
        // report gives an event even if it never retries the registry CAS.
        let other = h.other_host("build-2");
        let (tx_b, j_b) = h.start_with(&other, &["w1"]);
        h.bus
            .deliver_in_stream("w1", 10, 43, 1, note(Kind::Closed, "w1", 91, "other"));
        assert_eq!(h.bus.wait_settled(43).await, [Ev::Ack]);
        let holder = h.bus.lease_holder("seat.w1").unwrap();
        h.bus.fail_sends(Kind::Done, 0);
        let (tx_a, j_a) = h.start(&["w1"]);
        h.bus
            .wait_until(|| !h.bus.sent_containing("Cleanup: demo#90").is_empty())
            .await;
        stop_after_fetch(tx_a, j_a).await;
        assert_eq!(h.bus.lease_holder("seat.w1"), Some(holder));
        assert!(review.join("task.json").is_file());
        assert!(h.calls("codex").is_empty());
        if remnant || matches!(worker, Removed | FailedSave) {
            h.bus
                .deliver_in_stream("w1", 10, 45, 1, note(Kind::Assign, "w1", 90, "Again"));
            assert_eq!(h.bus.wait_settled(45).await, [Ev::Ack]);
            assert_eq!(h.calls("codex").len(), 1);
            assert!(!h.bus.trees().contains_key(&record.key()));
            assert!(h.bus.trees().contains_key("build-2.w1.demo-90"));
        } else {
            let held = &h.bus.trees()[&record.key()];
            assert_eq!(held.created_at, record.created_at);
            assert_eq!(held.handoff_position(), record.handoff_position());
            assert_eq!(held.seq, record.seq);
        }
        stop_after_fetch(tx_b, j_b).await;
        let pending = matches!(worker, Live | Uncertain | Nonempty);
        assert_eq!(dir.join("preserve").exists(), worker == Nonempty);
        assert_eq!(dir.join("src/.git").exists(), worker == Live);
        assert_eq!(dir.is_symlink(), worker == Uncertain);
        assert_eq!(owed(&h, 90).is_some(), pending);
        assert_eq!(
            h.bus.sent_containing("Cleanup: demo#90").len(),
            if pending { 1 } else { 2 }
        );
        if remnant {
            // A has published recovery and forgotten the intent. A new end
            // must still reach the surviving review once B releases the lease.
            assert!(dir.is_dir());
            let end = if worker == Remnant {
                note(Kind::Closed, "w1", 90, "closed")
            } else {
                landed_for(&h, "w1", 90, true)
            };
            h.bus.deliver_in_stream("w1", 10, 46, 1, end);
            h.bus
                .deliver_in_stream("w1", 10, 47, 1, note(Kind::Closed, "w1", 91, "barrier"));
            let (tx, j) = h.start(&["w1"]);
            assert_eq!(h.bus.wait_settled(47).await, [Ev::Ack]);
            stop_after_fetch(tx, j).await;
            assert_eq!(h.bus.events(46), [Ev::Ack]);
            assert!(!review.exists());
            assert_eq!(h.bus.ended("w1", "demo", 90), Some(46));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_returning_host_reports_committed_cleanup_without_taking_the_lease() {
    let h = harness();
    let dir = legacy_checkout(&h);
    h.bus.fail_sends(Kind::Done, 1);
    h.bus
        .deliver_in_stream("w1", 10, 42, 1, landed_for(&h, "w1", 90, false));
    let (tx, j) = h.start(&["w1"]);
    assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
    stop_after_fetch(tx, j).await;
    assert!(!dir.exists());
    let path = h.root.join("data/bridge/cleanup/w1.json");
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["receipts"][0]["position"],
        serde_json::json!([10, 42])
    );
    h.bus.steal_lease("seat.w1", "build-2 pid 9 (bridge)");
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| !h.bus.sent_containing("removed demo-90").is_empty())
        .await;
    stop_after_fetch(tx, j).await;
    assert_eq!(
        h.bus.lease_holder("seat.w1").as_deref(),
        Some("build-2 pid 9 (bridge)")
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

#[tokio::test(start_paused = true)]
async fn rejected_cleanup_results_survive_restart_in_order() {
    for reject_initial in [true, false] {
        let h = harness();
        let dir = obstruct_landing(&h);
        if reject_initial {
            h.bus.fail_sends(Kind::Done, 1);
        }
        let (tx, j) = h.start(&["w1"]);
        assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
        stop_after_fetch(tx, j).await;
        assert!(owed(&h, 90).is_some());
        std::fs::remove_dir_all(dir.join(hgl_ai_tree::REMOVING_FILE)).unwrap();
        if !reject_initial {
            h.bus.fail_sends(Kind::Done, 1);
            run_until_send_attempt(&h, "Cleanup: demo#90: removed").await;
            assert!(!dir.exists());
            assert_eq!(h.bus.sent_containing("Cleanup: demo#90").len(), 1);
        }
        let reports = restart_for_reports(&h, 2, || true).await;
        assert!(reports[0].body.contains("tried again"));
        assert!(reports[1].body.contains("removed demo-90"));
        assert!(!dir.exists());
        assert_eq!(
            std::fs::read_to_string(h.root.join("data/bridge/cleanup/w1.json")).unwrap(),
            "[]"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn unreadable_landing_marker_waits_for_proof_of_the_checkout() {
    for replacement in [false, true] {
        let h = harness();
        let dir = obstruct_landing(&h);
        let (tx, j) = h.start(&["w1"]);
        assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
        stop_after_fetch(tx, j).await;
        std::fs::remove_dir_all(dir.join(hgl_ai_tree::REMOVING_FILE)).unwrap();
        let mut file = hgl_ai_tree::read_task(&dir).unwrap();
        assert_eq!(
            owed(&h, 90).unwrap()["expected"],
            file.branch.as_deref().unwrap()
        );
        std::fs::write(dir.join("task.json"), "unreadable").unwrap();
        run_cleanup_pass(&h, 91).await;
        assert!(owed(&h, 90).is_some());
        assert!(dir.exists());
        if replacement {
            file.branch = Some("codex/q90-other".into());
        }
        hgl_ai_tree::write_task(&dir, &file).unwrap();
        run_cleanup_pass(&h, 92).await;
        assert_eq!(dir.exists(), replacement);
        assert!(owed(&h, 90).is_none());
        assert_eq!(
            h.bus.sent_containing("Cleanup: demo#90: removed").len(),
            usize::from(!replacement)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn legacy_checkout_survives_older_end_and_cleanup_retry() {
    for journal in [false, true] {
        let h = harness();
        let dir = legacy_checkout(&h);
        let sentinel = dir.join("src/local.txt");
        std::fs::write(&sentinel, "keep").unwrap();
        let end = note(Kind::Closed, "w1", 90, "closed");
        if journal {
            let p = h.root.join("data/bridge/cleanup/w1.json");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, r#"[{"repo":"demo","issue":90,"review":false,"end":35,"end_stream":10,"error":"retry","tries":1}]"#).unwrap();
        } else {
            h.bus.deliver_in_stream("w1", 10, 35, 2, end.clone());
        }
        let (tx, j) = h.start(&["w1"]);
        if journal {
            paused_until("old removal retired", || owed(&h, 90).is_none()).await;
        } else {
            h.bus
                .until("old end settled", || h.bus.events(35) == [Ev::Ack])
                .await;
        }
        assert!(sentinel.exists(), "journal={journal}");
        h.bus.deliver_in_stream("w1", 10, 42, 1, end);
        h.bus
            .until("later end settled", || h.bus.events(42) == [Ev::Ack])
            .await;
        stop_after_fetch(tx, j).await;
        assert!(!dir.exists());
    }
}

#[tokio::test(start_paused = true)]
async fn older_sendback_cannot_roll_back_a_legacy_handoff_before_cleanup() {
    for prior in [Some(10), Some(20), None] {
        let h = harness();
        let dir = legacy_checkout(&h);
        let mut file = hgl_ai_tree::read_task(&dir).unwrap();
        file.notes_stream = prior;
        hgl_ai_tree::write_task(&dir, &file).unwrap();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .deliver_in_stream("w1", 20, 35, 2, note(Kind::Sendback, "w1", 90, "delayed"));
        assert_eq!(h.bus.wait_settled(35).await, [Ev::Ack]);
        let replacement = prior == Some(10);
        let file = hgl_ai_tree::read_task(&dir).unwrap();
        assert_eq!(file.notes_stream, prior.map(|_| 20));
        let expected = if replacement {
            (Some(35), None)
        } else {
            (Some(40), Some(40))
        };
        assert_eq!(
            (file.handoff_seq, file.unfinished_assign(Some(20))),
            expected,
            "{prior:?}"
        );
        let rec = &h.bus.trees()["build-1.w1.demo-90"];
        assert_eq!((rec.handoff_seq, rec.assign_seq), expected);
        h.bus
            .deliver_in_stream("w1", 20, 37, 2, note(Kind::Closed, "w1", 90, "closed"));
        assert_eq!(h.bus.wait_settled(37).await, [Ev::Ack]);
        assert_eq!(dir.exists(), !replacement);
        if !replacement {
            h.bus
                .deliver_in_stream("w1", 20, 40, 2, note(Kind::Assign, "w1", 90, "unfinished"));
            assert_eq!(h.bus.wait_settled(40).await, [Ev::Ack]);
            assert!(
                h.calls("codex")
                    .last()
                    .unwrap()
                    .stdin
                    .contains("unfinished")
            );
            let file = hgl_ai_tree::read_task(&dir).unwrap();
            assert_eq!(
                (file.assign_done_stream, file.assign_done_seq),
                (Some(20), Some(40))
            );
        }
        stop_after_fetch(tx, j).await;
    }
}

#[tokio::test(start_paused = true)]
async fn legacy_assign_replays_after_the_running_followup() {
    for kind in [Kind::Note, Kind::Sendback] {
        let h = harness();
        let dir = legacy_checkout(&h);
        if kind == Kind::Sendback {
            // A retained tree has a distinct creation sequence and a later
            // handoff. Neither of them identifies the interrupted Assign.
            let mut file = hgl_ai_tree::read_task(&dir).unwrap();
            file.seq = Some(30);
            file.handoff_seq = Some(41);
            hgl_ai_tree::write_task(&dir, &file).unwrap();
        }
        let (started, gate) = h.gate_first_turn();
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .deliver_in_stream("w1", 10, 42, 1, note(kind, "w1", 90, "followup"));
        assert_eq!(started.next().await, "ready");
        h.bus
            .deliver_in_stream("w1", 10, 40, 2, note(Kind::Assign, "w1", 90, "interrupted"));
        // The next delivery settling proves the bridge handled the replay
        // before the follow-up can exit.
        h.bus
            .deliver_in_stream("w1", 10, 43, 1, note(Kind::Closed, "w1", 91, "other task"));
        assert_eq!(h.bus.wait_settled(43).await, [Ev::Ack]);
        let early = h.bus.events(40);
        gate.release();
        assert_eq!(h.bus.wait_settled(42).await, [Ev::Ack]);
        tokio::time::advance(h.opts.hub_retry).await;
        assert_eq!(h.bus.wait_settled(40).await, [Ev::Ack]);
        stop_after_fetch(tx, j).await;
        assert!(early.is_empty(), "{early:?}");
        assert_eq!(h.calls("codex").len(), 2, "{kind:?}");
        assert!(h.calls("codex")[1].stdin.contains("interrupted"));
        let file = hgl_ai_tree::read_task(&dir).unwrap();
        assert_eq!(
            (file.assign_done_stream, file.assign_done_seq),
            (Some(10), Some(40))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cleanup_orders_end_and_reused_checkout_by_stream_across_restart() {
    for journal in [false, true] {
        let mut h = harness();
        h.opts.cleanup_retry = Duration::from_millis(150);
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        h.bus
            .deliver_in_stream("w1", 10, 40, 1, note(Kind::Assign, "w1", 90, "original"));
        h.bus
            .until("original assignment", || h.bus.events(40) == [Ev::Ack])
            .await;
        h.bus
            .deliver_in_stream("w1", 20, 1, 1, note(Kind::Sendback, "w1", 90, "new stream"));
        h.bus
            .until("checkout reused", || h.bus.events(1) == [Ev::Ack])
            .await;
        stop_after_fetch(tx, j).await;
        let dir = h.work().join("w1/demo-90");
        let sentinel = dir.join("src/local.txt");
        std::fs::write(&sentinel, "keep").unwrap();
        let end = note(Kind::Closed, "w1", 90, "closed");
        if journal {
            let p = h.root.join("data/bridge/cleanup/w1.json");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, r#"[{"repo":"demo","issue":90,"review":false,"end":35,"end_stream":10,"error":"retry","tries":1}]"#).unwrap();
        } else {
            h.bus.deliver_in_stream("w1", 10, 35, 2, end.clone());
        }
        let (tx, j) = h.start(&["w1"]);
        if journal {
            paused_until("old removal retired", || owed(&h, 90).is_none()).await;
        } else {
            h.bus
                .until("delayed end settled", || h.bus.events(35) == [Ev::Ack])
                .await;
        }
        assert!(sentinel.exists(), "journal={journal}");
        assert!(h.bus.trees().contains_key("build-1.w1.demo-90"));
        let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
        if journal {
            std::fs::create_dir_all(obstruction.join("x")).unwrap();
        }
        h.bus.deliver_in_stream("w1", 20, 2, 1, end);
        h.bus
            .until("current end settled", || h.bus.events(2) == [Ev::Ack])
            .await;
        stop_after_fetch(tx, j).await;
        if journal {
            let entry = owed(&h, 90).unwrap();
            assert_eq!(entry["end_stream"], 20);
            assert_eq!(entry["end"], 2);
            std::fs::remove_dir_all(obstruction).unwrap();
            let (tx, j) = h.start(&["w1"]);
            h.bus
                .until("current removal retried", || owed(&h, 90).is_none())
                .await;
            stop_after_fetch(tx, j).await;
        }
        assert!(!dir.exists());
    }
}

/// hgl-ai#872: an owed removal whose settle failed to save survives a restart even though
/// the reassignment's turn ran: the tree's own records name the newer assignment, so the
/// replayed retry retires without removing the tree, and later task notes still route to it.
#[tokio::test(start_paused = true)]
async fn a_stale_owed_removal_replayed_across_a_restart_retires_after_the_reassignment_ran() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(150);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            91,
            "[claude] Assign: demo#91 Ninety-one",
        ),
    );
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-91");
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
    let pushed = commit(&h.git, &src, "work.txt", "pushed\n", "w1's work");
    push(&h, &src, &branch);
    std::fs::write(src.join("local.txt"), "uncommitted\n").unwrap();
    let created = hgl_ai_tree::read_task(&dir).unwrap().created_at.clone();

    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let l = h.bus.push("w1", landed_for(&h, "w1", 91, false));
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    paused_until("the retry owed the removal again", || {
        owed(&h, 91).is_some_and(|o| o["tries"].as_u64() >= Some(2))
    })
    .await;
    std::fs::remove_dir_all(&obstruction).unwrap();

    // The reassignment's turn runs in the retained tree and settles the owed removal.
    let a2 = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 91, "[claude] Assign: demo#91 Again"),
    );
    paused_until("reassigned", || h.bus.events(a2) == [Ev::Ack]).await;
    assert!(src.join("local.txt").exists());
    assert!(owed(&h, 91).is_none());
    stop_paused(tx, j).await;

    // The settle's save failed and the bridge restarted: the owed entry is back as it was.
    let p = h.root.join("data/bridge/cleanup/w1.json");
    std::fs::write(
        &p,
        serde_json::json!([{
            "repo": "demo", "issue": 91, "review": false, "end": l,
            "expected": branch, "error": "the save failed", "tries": 3,
        }])
        .to_string(),
    )
    .unwrap();
    let (tx, j) = h.start(&["w1"]);
    paused_until("the replayed retry retired", || owed(&h, 91).is_none()).await;
    settle(Duration::from_millis(400)).await;
    assert!(
        src.join("local.txt").exists(),
        "the tree keeps its uncommitted work"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().created_at,
        created,
        "the retained tree, not a fresh one"
    );
    assert!(
        h.bus.trees().contains_key("build-1.w1.demo-91"),
        "still registered"
    );

    // Subsequent task notes still route to the retained tree.
    let mut sb = note(
        Kind::Sendback,
        "w1",
        91,
        "[claude] Sendback: demo#91 findings",
    );
    sb.branch = Some(branch);
    sb.head = Some(pushed);
    let s = h.bus.push("w1", sb);
    paused_until("sendback acked", || h.bus.events(s) == [Ev::Ack]).await;
    assert_eq!(
        h.calls("codex").last().unwrap().cwd,
        src.display().to_string(),
        "the sendback ran in the retained tree"
    );
    assert!(src.join("local.txt").exists());
    stop_paused(tx, j).await;
}
