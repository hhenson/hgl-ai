//! hgl-ai#538 (PROTO-25): the bridge's daily report removes its own merged, clean trees
//! under their turn lock, and lists the kept ones with the reason.

use super::*;
use hgl_ai_tree::clean::Pull;

/// One daily report of a bridge serving `seats`, run directly and awaited; its body. The
/// report a bridge runs at its start can come before its seats are served, judging none
/// of their trees (the hosted runner's timeout, controller seq 8500): tests do not race it.
async fn report_serving(h: &H, seats: &[&str]) -> String {
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    for s in h
        .cfg
        .seats
        .iter()
        .filter(|s| seats.contains(&s.name.as_str()))
    {
        let rt = Arc::new(crate::SeatRt::new(s.clone(), Arc::default()));
        crate::lock(&bridge.served).insert(s.name.clone(), rt);
    }
    let before = h.bus.sent_containing("work_root uses").len();
    bridge.report(None).await;
    let sent = h.bus.sent_containing("work_root uses");
    assert_eq!(sent.len(), before + 1, "one report");
    sent[before].body.clone()
}

/// Commit and push work in the tree at `dir`, and have GitHub hold it in pull request `pr`,
/// merged at that head. Returns the head.
fn pushed_and_merged(h: &H, dir: &std::path::Path, pr: u64) -> String {
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(dir).unwrap().branch.unwrap();
    // Its own content: trees made in the same second never share a commit id.
    commit(
        &h.git,
        &src,
        "work.txt",
        &format!("done {pr}\n"),
        &format!("the work of {pr}"),
    );
    h.git
        .run(
            &src,
            ["push", "--quiet", "origin", &format!("HEAD:{branch}")],
        )
        .unwrap();
    let head = h
        .git
        .run(&src, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    h.prs.by_sha.lock().unwrap().insert(
        head.clone(),
        vec![Pull {
            number: pr,
            merged: true,
            head: head.clone(),
        }],
    );
    head
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_report_removes_merged_clean_trees_and_lists_the_kept() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    for n in [60, 61] {
        let a = h.bus.push(
            "w1",
            note(Kind::Assign, "w1", n, &format!("[claude] Assign: demo#{n}")),
        );
        eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    }
    stop(tx, j).await;
    let (clean, dirty) = (h.work().join("w1/demo-60"), h.work().join("w1/demo-61"));
    pushed_and_merged(&h, &clean, 12);
    pushed_and_merged(&h, &dirty, 13);
    std::fs::write(dirty.join("src/notes.txt"), "a draft").unwrap();
    let report = report_serving(&h, &["w1"]).await;
    let r = &report;
    assert!(r.contains("- build-1.w1.demo-60 ("), "{r}");
    assert!(
        r.contains("Kept:\n- build-1.w1.demo-61: untracked notes.txt"),
        "{r}"
    );
    assert!(!clean.exists(), "removed");
    assert!(
        !h.bus.trees().contains_key("build-1.w1.demo-60"),
        "deregistered"
    );
    assert!(dirty.join("src/notes.txt").exists(), "kept whole");
}

/// A tree whose turn lock a turn holds is not judged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_turn_lock_keeps_the_tree_unjudged() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 63, "[claude] Assign: demo#63"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let dir = h.work().join("w1/demo-63");
    pushed_and_merged(&h, &dir, 14);
    let held = FileLock::try_exclusive(&dir.join(crate::lock::TURN_LOCK))
        .unwrap()
        .unwrap();
    let report = report_serving(&h, &["w1"]).await;
    assert!(!report.contains("Removed"), "{report}");
    drop(held);
    assert!(dir.join("src/work.txt").exists(), "not judged while held");
}

/// r6 on 213acbce: a record of a tree made anew at the key since the listing (another
/// `seq`) survives the removal of the old tree; it is deregistered only while the record
/// held is its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_newer_record_at_the_key_survives_the_removal() {
    use hgl_ai_tree::Registry as _;
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 64, "[claude] Assign: demo#64"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let dir = h.work().join("w1/demo-64");
    pushed_and_merged(&h, &dir, 15);
    let key = "build-1.w1.demo-64";
    let mut newer = h.bus.trees()[key].clone();
    newer.seq = Some(newer.seq.unwrap_or(0) + 1000);
    newer.created_at = "2099-01-01T00:00:00Z".into();
    h.bus.tree_put(&newer).await.unwrap();
    let report = report_serving(&h, &["w1"]).await;
    assert!(
        report.contains("Removed, merged and clean:\n- build-1.w1.demo-64 ("),
        "{report}"
    );
    assert!(!dir.exists(), "removed");
    assert_eq!(
        h.bus.trees().get(key),
        Some(&newer),
        "the newer record kept"
    );
}

/// r6 on 213acbce: removal needs a known hold; an unreadable one runs none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_hold_runs_no_removal() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 65, "[claude] Assign: demo#65"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let dir = h.work().join("w1/demo-65");
    pushed_and_merged(&h, &dir, 16);
    h.bus.set_state_down(true);
    let report = report_serving(&h, &["w1"]).await;
    assert!(
        report.contains("Clean removal: not run; the hold could not be read."),
        "{report}"
    );
    assert!(dir.join("src/work.txt").exists(), "not removed");
}

/// r6 on 8693d96e: a removal stopped before git removed the checkout, a file added since,
/// is a tree again, judged anew and kept, registered as it was; a turn lock that cannot be
/// taken as it is keeps a stopped removal too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_removal_keeps_its_registration_until_the_checkout_goes() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    for n in [66, 67, 68] {
        let a = h.bus.push(
            "w1",
            note(Kind::Assign, "w1", n, &format!("[claude] Assign: demo#{n}")),
        );
        eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    }
    stop(tx, j).await;
    let (late, odd) = (h.work().join("w1/demo-66"), h.work().join("w1/demo-67"));
    let lockless = h.work().join("w1/demo-68");
    for (dir, pr) in [(&late, 17), (&odd, 18), (&lockless, 19)] {
        let head = pushed_and_merged(&h, dir, pr);
        let f = hgl_ai_tree::read_task(dir).unwrap();
        let c = serde_json::json!({ "task": f, "head": head });
        std::fs::write(
            dir.join(hgl_ai_tree::clean::CLEANING_FILE),
            serde_json::to_string(&c).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(dir.join("task.json")).unwrap();
    }
    std::fs::write(late.join("src/late.txt"), "late").unwrap();
    std::fs::remove_file(odd.join(crate::lock::TURN_LOCK)).unwrap();
    std::fs::create_dir(odd.join(crate::lock::TURN_LOCK)).unwrap();
    // Round 5: the record alone, no turn lock at all: finishing never runs without one.
    for e in std::fs::read_dir(&lockless).unwrap().flatten() {
        if e.file_name() != hgl_ai_tree::clean::CLEANING_FILE {
            let p = e.path();
            if p.is_dir() {
                std::fs::remove_dir_all(&p).unwrap();
            } else {
                std::fs::remove_file(&p).unwrap();
            }
        }
    }
    let report = report_serving(&h, &["w1"]).await;
    let r = &report;
    assert!(
        r.contains("- build-1.w1.demo-66: untracked late.txt"),
        "{r}"
    );
    assert!(r.contains("- build-1.w1.demo-67: turn lock"), "{r}");
    assert!(r.contains("- build-1.w1.demo-68: turn lock"), "{r}");
    assert!(lockless.join(hgl_ai_tree::clean::CLEANING_FILE).is_file());
    assert!(late.join("task.json").is_file() && late.join("src/late.txt").exists());
    assert!(
        h.bus.trees().contains_key("build-1.w1.demo-66"),
        "still registered"
    );
    assert!(odd.join("src/work.txt").exists(), "kept whole");
    assert!(
        h.bus.trees().contains_key("build-1.w1.demo-67"),
        "still registered"
    );
}

/// r6 on 38410847 (round 5, P1): a new review replaces its old tree only when that tree's
/// `task.json` is a readable record of it; a directory there keeps it all, handoff included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_review_keeps_a_tree_whose_record_cannot_be_read() {
    let h = harness();
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let (tx, j) = h.start(&["r1"]);
    let mut rv = note(Kind::Review, "r1", 70, "[claude] Review: demo#70");
    rv.head = Some(head.clone());
    let a = h.bus.push("r1", rv);
    eventually("reviewed", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let dir = h.work().join("r1/demo-70-review");
    std::fs::remove_file(dir.join("task.json")).unwrap();
    std::fs::create_dir(dir.join("task.json")).unwrap();
    std::fs::write(dir.join("handoff.md"), "notes").unwrap();
    let (tx, j) = h.start(&["r1"]);
    let mut rv = note(Kind::Review, "r1", 70, "[claude] Review: demo#70");
    rv.head = Some(head);
    let b = h.bus.push("r1", rv);
    eventually("the review handled", || h.bus.progressed(b)).await;
    stop(tx, j).await;
    assert!(dir.join("handoff.md").exists(), "kept");
    assert!(dir.join("task.json").is_dir() && dir.join("src").is_dir());
}
