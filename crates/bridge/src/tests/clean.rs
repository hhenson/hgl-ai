//! hgl-ai#538 (PROTO-25): the bridge's daily report removes its own merged, clean trees
//! under their turn lock, lists the kept ones with the reason, and an `assign` or
//! `sendback` clears the recorded pull request.

use super::*;
use hgl_ai_tree::clean::PrState;

/// Commit and push work in the seat's tree of `demo#issue`, and record it as pull request
/// `pr`'s at that head. Returns the head.
fn pushed_and_recorded(h: &H, dir: &std::path::Path, pr: u64) -> String {
    let src = dir.join("src");
    let f = hgl_ai_tree::read_task(dir).unwrap();
    let branch = f.branch.clone().unwrap();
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
    let mut f = f;
    f.pr = Some(pr);
    f.pr_head = Some(head.clone());
    hgl_ai_tree::write_task(dir, &f).unwrap();
    head
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_report_removes_merged_clean_trees_and_lists_the_kept() {
    let mut h = harness();
    h.opts.report_every = Duration::from_secs(3600);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    for n in [60, 61] {
        let a = h.bus.push(
            "w1",
            note(Kind::Assign, "w1", n, &format!("[claude] Assign: demo#{n}")),
        );
        eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    }
    let (clean, dirty) = (h.work().join("w1/demo-60"), h.work().join("w1/demo-61"));
    let head = pushed_and_recorded(&h, &clean, 12);
    let other = pushed_and_recorded(&h, &dirty, 13);
    std::fs::write(dirty.join("src/notes.txt"), "a draft").unwrap();
    h.prs.lock().unwrap().insert(12, PrState::Merged { head });
    h.prs
        .lock()
        .unwrap()
        .insert(13, PrState::Merged { head: other });
    stop(tx, j).await;
    // The report of a bridge serving w1: the next daily report.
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

/// The decision on #538: an `assign` or `sendback` clears the recorded pull request and
/// head, so a reused tree is not removed by its earlier pull request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sendback_clears_the_recorded_pull_request() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 62, "[claude] Assign: demo#62"),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-62");
    pushed_and_recorded(&h, &dir, 14);
    let s = h.bus.push(
        "w1",
        note(Kind::Sendback, "w1", 62, "[claude] Sent back: one finding"),
    );
    eventually("sendback acked", || h.bus.events(s) == [Ev::Ack]).await;
    let f = hgl_ai_tree::read_task(&dir).unwrap();
    assert_eq!((f.pr, f.pr_head), (None, None));
    stop(tx, j).await;
}
