use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_sent_before_its_task_ended_is_acked_without_a_turn() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let assign = note(Kind::Assign, "w1", 20, "[claude] Assign: demo#20 Twenty");
    let a = h.bus.push("w1", assign.clone());
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let l = h.bus.push(
        "w1",
        note(Kind::Landed, "w1", 20, "[claude] Landed: demo#20"),
    );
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
    let l = h.bus.push(
        "w1",
        note(Kind::Landed, "w1", 21, "[claude] Landed: demo#21"),
    );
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
    let l = h.bus.push(
        "w1",
        note(Kind::Landed, "w1", 22, "[claude] Landed: demo#22"),
    );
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
    let landed = note(Kind::Landed, "w1", 40, "[claude] Landed: demo#40");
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
    let l = h.bus.push(
        "w1",
        note(Kind::Landed, "w1", 41, "[claude] Landed: demo#41"),
    );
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
    let landed = note(Kind::Landed, "w1", 50, "[claude] Landed: demo#50");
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

/// hgl-ai#538 (PROTO-25 rule 5, review 6123144403): an end naming a generation removes a
/// tree of that generation only. Replayed after the task was reassigned (after the hub's
/// duplicate window), it is acked and touches nothing: the new tree stays, and the new
/// generation's notes are not moot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_of_an_older_generation_leaves_a_reassigned_task_alone() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let dir = h.work().join("w1/demo-70");
    let generation = |dir: &std::path::Path| hgl_ai_tree::read_task(dir).unwrap().generation;
    let first = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 70, "[claude] Assign: demo#70 Seventy"),
    );
    eventually("first assign acked", || h.bus.events(first) == [Ev::Ack]).await;
    assert_eq!(
        generation(&dir),
        Some(first),
        "the assign's sequence is the generation"
    );
    let mut end = note(
        Kind::Closed,
        "all",
        70,
        "[coord] Closed: demo#70 (generation 1)",
    );
    end.generation = Some(first);
    let e = h.bus.push("w1", end.clone());
    eventually("the end acked", || h.bus.events(e) == [Ev::Ack]).await;
    assert!(!dir.exists(), "its generation's tree removed");
    assert_eq!(h.bus.ended("w1", "demo", 70), Some(e));
    // Reassigned: a new generation.
    let second = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 70, "[claude] Assign: demo#70 again"),
    );
    eventually("the reassignment runs", || {
        h.bus.events(second) == [Ev::Ack]
    })
    .await;
    assert_eq!(generation(&dir), Some(second));
    // The old end published again, later in the stream.
    let replay = h.bus.push("w1", end);
    eventually("the replay acked", || h.bus.events(replay) == [Ev::Ack]).await;
    assert!(dir.join("src").exists(), "the new generation's tree stays");
    assert_eq!(
        h.bus.ended("w1", "demo", 70),
        Some(e),
        "no end recorded for it"
    );
    // A note of the new generation sent before the replay still runs.
    let calls = h.calls("codex").len();
    let answer = h
        .bus
        .push("w1", note(Kind::Answer, "w1", 70, "[claude] Answer: go on"));
    eventually("the new generation's note runs", || {
        h.bus.events(answer) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), calls + 1);
    // An end of the current generation removes it.
    let mut current = note(
        Kind::Landed,
        "all",
        70,
        "[coord] Landed: demo#70 (generation 2)",
    );
    current.generation = Some(second);
    let c = h.bus.push("w1", current);
    eventually("the current end acked", || h.bus.events(c) == [Ev::Ack]).await;
    assert!(!dir.exists());
    stop(tx, j).await;
}
