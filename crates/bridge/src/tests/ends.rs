use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_sent_before_its_task_ended_is_acked_without_a_turn() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 20, "[claude] Assign: demo#20 Twenty");
    let a = h.bus.push("w1", assign.clone());
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let l = h.bus.push("w1", landed_for(&h, "w1", 20, false));
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-20");
    assert!(!dir.exists());
    // JetStream hands the assign out again after the end (a redelivery, a moved seat).
    h.bus.redeliver("w1", a, assign.clone());
    eventually("acked again", || h.bus.events(a) == [Ev::Ack, Ev::Ack]).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.calls("codex").len(), 1, "no turn for the ended task");
    assert!(!dir.exists(), "no tree for the ended task");
    stop(tx, j).await;

    // Remembered across a restart (under data_dir).
    let (tx, j) = h.start(&["w1"]);
    h.bus.redeliver("w1", a, assign.clone());
    eventually("acked after the restart", || h.bus.events(a).len() == 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(!dir.exists());
    // An `assign` sent after the end starts the task again.
    let again = h.bus.push("w1", assign);
    eventually("the new assign runs", || h.bus.events(again) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    assert!(dir.exists());
    stop(tx, j).await;
}

/// The seat moves to another host after its task ended: the hub's `HGL_ENDED` record, not
/// the first host's cache, tells the new host the redelivered assignment is moot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let l = h.bus.push("w1", landed_for(&h, "w1", 21, false));
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert_eq!(
        h.bus.ended("w1", "demo", 21),
        Some(l),
        "recorded on the hub"
    );
    stop(tx, j).await;

    let b = h.other_host("build-2");
    let (tx, j) = h.start_with(&b, &["w1"]);
    h.bus.redeliver("w1", a, assign.clone());
    eventually("acked on the new host", || {
        h.bus.events(a) == [Ev::Ack, Ev::Ack]
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.calls("codex").len(), 1, "no turn for the ended task");
    let dir_b = h.root.join("build-2/work/w1/demo-21");
    assert!(!dir_b.exists(), "no tree for the ended task");
    assert!(
        !h.root.join("build-2/data/bridge/ended/w1.json").exists(),
        "the new host's cache had no record of it"
    );
    // An `assign` sent after the end starts the task again, on the new host.
    let again = h.bus.push("w1", assign);
    eventually("the new assign runs", || h.bus.events(again) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 2);
    assert!(dir_b.exists());
    stop(tx, j).await;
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
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redelivered_end_leaves_a_restarted_task_running() {
    let h = harness();
    let (pid, gate) = held_after_the_first(&h);
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 40, "[claude] Assign: demo#40 Forty");
    let a = h.bus.push("w1", assign.clone());
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let landed = landed_for(&h, "w1", 40, false);
    let l = h.bus.push("w1", landed.clone());
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-40");
    assert!(!dir.exists());
    let again = h.bus.push("w1", assign);
    eventually("the restart runs", || pid.exists()).await;
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(again));

    h.bus.redeliver("w1", l, landed);
    eventually("acked again", || h.bus.events(l) == [Ev::Ack, Ev::Ack]).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(alive(pid_in(&pid)), "the restart's turn still runs");
    assert!(dir.join("src").exists(), "and its tree stays");
    assert!(h.bus.events(again).is_empty());
    assert_eq!(h.bus.sent_containing("Cleanup: demo#40").len(), 1);
    std::fs::write(&gate, "").unwrap();
    eventually("the restart acked", || h.bus.events(again) == [Ev::Ack]).await;
    assert!(dir.exists());
    stop(tx, j).await;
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
    eventually("restart assigned", || h.bus.events(again) == [Ev::Ack]).await;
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
    assert_eq!(h.bus.ended("w1", "demo", 632), Some(l));
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().branch.as_deref(),
        Some("claude/other-pr")
    );
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, Some(again));
    stop(tx, j).await;
}
