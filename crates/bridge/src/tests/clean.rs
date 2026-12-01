//! hgl-ai#538 (PROTO-25): the bridge's daily report removes its own merged, clean trees
//! under their turn lock, and lists the kept ones with the reason.

use super::*;
use hgl_ai_tree::clean::Pull;

/// Commit and push work in the tree at `dir`, and have GitHub hold it in pull request `pr`,
/// merged at that head. Returns the head.
fn pushed_and_merged(h: &H, dir: &std::path::Path, pr: u64) -> String {
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(dir).unwrap().branch.unwrap();
    commit(&h.git, &src, "work.txt", "done\n", "the work");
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
    // The next bridge serving w1 runs its daily report at start.
    let (tx, j) = h.start(&["w1"]);
    eventually("the report", || {
        !h.bus
            .sent_containing("Removed, merged and clean")
            .is_empty()
    })
    .await;
    stop(tx, j).await;
    let r = &h.bus.sent_containing("Removed, merged and clean")[0].body;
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
    let (tx, j) = h.start(&["w1"]);
    eventually("the report", || {
        !h.bus.sent_containing("work_root uses").is_empty()
    })
    .await;
    stop(tx, j).await;
    drop(held);
    assert!(dir.join("src/work.txt").exists(), "not judged while held");
}
