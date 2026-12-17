//! hgl-ai#55: a task moved back into its kept tree. Two trees of one host never share a
//! local branch (the controller's decision on PR 75): each moves only by its own actions.

use super::*;

/// What a move to w2 and back leaves: the harness, the task's branch, w1's tree, w1's
/// pushed commit, w2's pushed commit, and the sequence of the sendback that moved it.
struct Moved {
    h: H,
    branch: String,
    dir1: PathBuf,
    src2: PathBuf,
    theirs: String,
    s: u64,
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

fn head(h: &H, src: &std::path::Path) -> String {
    h.git
        .run(src, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string()
}

fn status(h: &H, src: &std::path::Path) -> String {
    h.git.run(src, ["status", "--porcelain"]).unwrap()
}

/// w1 takes demo#55 at simple, commits and pushes; a sendback moves it to w2, on this host,
/// at complex; w2 commits on a local branch of its own and pushes. w1's tree is untouched.
async fn moved_to_w2() -> Moved {
    let mut h = harness();
    h.opts.prep_retry = Duration::from_millis(100);
    let mut w2 = h.cfg.seats[0].clone();
    w2.name = seat("w2");
    h.cfg.seats.push(w2);
    h.cfg.validate().unwrap();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));

    let (tx, j) = h.start(&["w1"]);
    let mut n = note(Kind::Assign, "w1", 55, "[claude] Assign: demo#55 Keep it");
    n.class = Some(TaskClass::Simple);
    let a = h.bus.push("w1", n);
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir1 = h.work().join("w1/demo-55");
    let src1 = dir1.join("src");
    let branch = hgl_ai_tree::read_task(&dir1).unwrap().branch.unwrap();
    commit(&h.git, &src1, "w1.txt", "w1\n", "w1's work");
    push(&h, &src1, &branch);
    let mine = head(&h, &src1);
    stop(tx, j).await;

    let (tx, j) = h.start(&["w2"]);
    let mut sb = note(Kind::Sendback, "w2", 55, "[claude] Sent back: demo#55");
    sb.class = Some(TaskClass::Complex);
    let s = h.bus.push("w2", sb);
    eventually("sendback acked", || h.bus.events(s) == [Ev::Ack]).await;
    let dir2 = h.work().join("w2/demo-55");
    let f2 = hgl_ai_tree::read_task(&dir2).unwrap();
    let own = format!("{branch}@w2");
    assert_eq!(
        (f2.branch.as_deref(), f2.local()),
        (Some(branch.as_str()), Some(own.as_str())),
        "a local branch of its own, pushing to the task's"
    );
    assert!(
        h.calls("codex")
            .last()
            .unwrap()
            .stdin
            .contains(&format!("push with `git push origin HEAD:{branch}`")),
        "the prompt names the push"
    );
    let src2 = dir2.join("src");
    let theirs = commit(&h.git, &src2, "w2.txt", "w2\n", "w2's work");
    push(&h, &src2, &branch);
    stop(tx, j).await;
    assert_eq!(head(&h, &src1), mine, "w2's commit did not move w1");
    assert_eq!(status(&h, &src1), "");
    Moved {
        h,
        branch,
        dir1,
        src2,
        theirs,
        s,
    }
}

/// Start w1 after its startup report, whose listing would otherwise race the turn's record.
async fn start_w1(
    h: &H,
) -> (
    watch::Sender<RunState>,
    tokio::task::JoinHandle<hgl_ai_bridge::Result<()>>,
) {
    let reports = h.bus.sent_containing("work_root uses").len();
    let (tx, j) = h.start(&["w1"]);
    eventually("startup report", || {
        h.bus.sent_containing("work_root uses").len() > reports
    })
    .await;
    (tx, j)
}

fn back(h: &H) -> u64 {
    h.bus.push(
        "w1",
        note(Kind::Sendback, "w1", 55, "[claude] Sent back: demo#55"),
    )
}

/// The move back: w1's kept tree takes w2's class, at its sequence, and w2's commits, in
/// its index and files; a later sendback below that class leaves it where it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_moved_back_takes_the_newest_class_and_the_pushed_commits() {
    let Moved {
        h, dir1, theirs, s, ..
    } = moved_to_w2().await;
    let calls = h.calls("codex").len();
    let (tx, j) = start_w1(&h).await;
    let b = back(&h);
    eventually("sendback to w1 acked", || h.bus.events(b) == [Ev::Ack]).await;
    let f = hgl_ai_tree::read_task(&dir1).unwrap();
    assert_eq!(
        (f.class, f.class_seq, f.handoff_seq),
        (Some(TaskClass::Complex), Some(s), Some(b)),
        "w2's class, at its sequence"
    );
    let w1 = &h.bus.trees()["build-1.w1.demo-55"];
    assert_eq!(
        (w1.class, w1.class_seq),
        (Some(TaskClass::Complex), Some(s))
    );
    let src1 = dir1.join("src");
    assert_eq!(head(&h, &src1), theirs, "w2's pushed commits");
    assert_eq!(
        std::fs::read_to_string(src1.join("w2.txt")).unwrap(),
        "w2\n"
    );
    assert_eq!(status(&h, &src1), "");
    assert!(
        h.calls("codex")[calls..]
            .iter()
            .any(|c| c.stdin.contains("\nTask class: complex.\n"))
    );
    stop(tx, j).await;

    let (tx, j) = h.start(&["w1"]);
    let mut low = note(Kind::Sendback, "w1", 55, "[claude] Sent back: demo#55");
    low.class = Some(TaskClass::Standard);
    let l = h.bus.push("w1", low);
    eventually("lower sendback acked", || h.bus.events(l) == [Ev::Ack]).await;
    let f = hgl_ai_tree::read_task(&dir1).unwrap();
    assert_eq!(
        (f.class, f.class_seq, f.handoff_seq),
        (Some(TaskClass::Complex), Some(s), Some(l))
    );
    stop(tx, j).await;
}

/// w2's push lands while w1's turn runs: w1's tree does not move under it, and the next
/// handoff brings it to that push.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_during_the_turn_waits_for_the_next_handoff() {
    let Moved {
        h,
        branch,
        dir1,
        src2,
        theirs,
        ..
    } = moved_to_w2().await;
    let later = commit(&h.git, &src2, "w2b.txt", "w2b\n", "w2 later");
    h.script(
        "codex",
        &format!(
            "if [ \"$HGL_AI_SEAT\" = w1 ]; then GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C '{}' push --quiet origin HEAD:refs/heads/{branch}; fi\ncat '{}'",
            src2.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let src1 = dir1.join("src");
    let (tx, j) = start_w1(&h).await;
    let b = back(&h);
    eventually("sendback to w1 acked", || h.bus.events(b) == [Ev::Ack]).await;
    let pushed = h
        .git
        .run(
            &src2,
            ["ls-remote", "origin", &format!("refs/heads/{branch}")],
        )
        .unwrap();
    assert!(pushed.starts_with(&later), "pushed mid-turn: {pushed}");
    assert_eq!(head(&h, &src1), theirs, "not moved under the turn");
    assert!(!src1.join("w2b.txt").exists());
    assert_eq!(status(&h, &src1), "");
    let b2 = back(&h);
    eventually("next sendback acked", || h.bus.events(b2) == [Ev::Ack]).await;
    assert_eq!(head(&h, &src1), later);
    assert_eq!(
        std::fs::read_to_string(src1.join("w2b.txt")).unwrap(),
        "w2b\n"
    );
    assert_eq!(status(&h, &src1), "");
    stop(tx, j).await;
}

/// The bot's P1 and r1's major 1 on PR 75: w1 has an unpushed commit to a file w2's push
/// also changed. The handoff starts no turn on the stale tree: it is held, not acked, and
/// the controller is told once with a `blocked` note naming the tree and the file. Once w1's
/// tree is put right, the held note runs.
#[tokio::test(start_paused = true)]
async fn a_conflicting_unpushed_change_blocks_the_handoff() {
    let Moved { h, dir1, .. } = moved_to_w2().await;
    let src1 = dir1.join("src");
    let ours = commit(&h.git, &src1, "w2.txt", "w1's own\n", "w1 unpushed");
    let calls = h.calls("codex").len();
    let (tx, j) = start_w1(&h).await;
    let b = back(&h);
    let blocked = || {
        h.bus
            .sent()
            .into_iter()
            .filter(|n| n.kind == Kind::Blocked)
            .collect::<Vec<_>>()
    };
    paused_until("blocked", || !blocked().is_empty()).await;
    settle(Duration::from_millis(500)).await;
    assert!(h.bus.events(b).is_empty(), "held: {:?}", h.bus.events(b));
    let told = blocked();
    assert_eq!(told.len(), 1, "told once");
    assert_eq!(told[0].recipient.as_str(), "claude", "the controller");
    let sidecars: Vec<_> = h
        .bus
        .events_published()
        .into_iter()
        .filter(|event| event.kind == hgl_ai_proto::EventKind::Blocked)
        .collect();
    assert_eq!(sidecars, [hgl_ai_proto::Event::for_note(&told[0]).unwrap()]);
    let body = &told[0].body;
    assert!(body.contains(&dir1.display().to_string()), "{body}");
    assert!(
        body.contains("diverged") && body.contains("(w2.txt)"),
        "{body}"
    );
    assert_eq!(h.calls("codex").len(), calls, "no turn on the stale tree");
    assert_eq!(head(&h, &src1), ours);
    assert_eq!(
        std::fs::read_to_string(src1.join("w2.txt")).unwrap(),
        "w1's own\n"
    );
    assert_eq!(status(&h, &src1), "");
    // Put right by hand: the held note runs.
    h.git
        .run(&src1, ["reset", "--quiet", "--hard", "HEAD~"])
        .unwrap();
    paused_until("acked once it heals", || h.bus.events(b) == [Ev::Ack]).await;
    assert_eq!(
        std::fs::read_to_string(src1.join("w2.txt")).unwrap(),
        "w2\n"
    );
    stop_paused(tx, j).await;
}

/// hgl-ai#89: a transient preparation failure just before does not suppress the `blocked`
/// note; each is told once on its own.
#[tokio::test(start_paused = true)]
async fn a_prep_failure_before_does_not_suppress_blocked() {
    let Moved { h, dir1, .. } = moved_to_w2().await;
    let src1 = dir1.join("src");
    commit(&h.git, &src1, "w2.txt", "w1's own\n", "w1 unpushed");
    let (origin, away) = (h.root.join("demo.git"), h.root.join("demo.git.away"));
    assert!(origin.is_dir(), "{}", origin.display());
    std::fs::rename(&origin, &away).unwrap();
    let (tx, j) = start_w1(&h).await;
    let b = back(&h);
    let told = |what: &str| h.bus.sent_containing(what);
    paused_until("prep failure told", || {
        !told("could not prepare").is_empty()
    })
    .await;
    std::fs::rename(&away, &origin).unwrap();
    let blocked = || {
        h.bus
            .sent()
            .into_iter()
            .filter(|n| n.kind == Kind::Blocked)
            .count()
    };
    paused_until("blocked told", || blocked() == 1).await;
    settle(Duration::from_millis(500)).await;
    assert_eq!(blocked(), 1, "told once");
    assert_eq!(told("could not prepare").len(), 1, "told once");
    assert!(h.bus.events(b).is_empty(), "held: {:?}", h.bus.events(b));
    stop_paused(tx, j).await;
}

/// hgl-ai#89: the cleanup receipt names the local branch it deleted, the tree's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleanup_names_the_trees_own_branch() {
    let Moved { h, branch, .. } = moved_to_w2().await;
    let (tx, j) = h.start(&["w2"]);
    let l = h.bus.push("w2", landed_for(&h, "w2", 55, false));
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    let done = h.bus.sent_containing("Cleanup: demo#55 on build-1/w2");
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(
        done[0]
            .body
            .contains(&format!("deleted local branch {branch}@w2;")),
        "{}",
        done[0].body
    );
    stop(tx, j).await;
}

/// The `blocked` notes sent to the controller.
fn blocked_told(h: &H) -> usize {
    h.bus
        .sent()
        .into_iter()
        .filter(|n| n.kind == Kind::Blocked)
        .count()
}

/// r6's finding 2 on PR 94: a `blocked` notice the hub did not take is sent again on the
/// next preparation, and then only once.
#[tokio::test(start_paused = true)]
async fn a_failed_blocked_send_is_sent_again() {
    let Moved { h, dir1, .. } = moved_to_w2().await;
    commit(
        &h.git,
        &dir1.join("src"),
        "w2.txt",
        "w1's own\n",
        "w1 unpushed",
    );
    h.bus.fail_sends(Kind::Blocked, 1);
    let (tx, j) = start_w1(&h).await;
    let b = back(&h);
    paused_until("blocked told", || blocked_told(&h) == 1).await;
    settle(Duration::from_millis(1500)).await;
    assert_eq!(blocked_told(&h), 1, "told once");
    let sidecars: Vec<_> = h
        .bus
        .events_published()
        .into_iter()
        .filter(|event| event.kind == hgl_ai_proto::EventKind::Blocked)
        .collect();
    assert_eq!(sidecars.len(), 1, "the failed note had no event");
    assert!(h.bus.events(b).is_empty(), "held: {:?}", h.bus.events(b));
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_blocked_event_does_not_fail_the_note() {
    let Moved { h, dir1, .. } = moved_to_w2().await;
    commit(
        &h.git,
        &dir1.join("src"),
        "w2.txt",
        "w1's own\n",
        "w1 unpushed",
    );
    h.bus.fail_event_publishes(1);
    let (tx, j) = start_w1(&h).await;
    back(&h);
    paused_until("blocked told", || blocked_told(&h) == 1).await;
    assert!(
        h.bus
            .events_published()
            .into_iter()
            .all(|event| event.kind != hgl_ai_proto::EventKind::Blocked)
    );
    stop_paused(tx, j).await;
}

/// r6's finding 5 on PR 94: a retry that finds the turn lock held (`Busy`, before any
/// refresh) does not repeat the `blocked` notice for the same unresolved conflict.
#[tokio::test(start_paused = true)]
async fn a_busy_retry_does_not_repeat_the_blocked_notice() {
    let Moved { mut h, dir1, .. } = moved_to_w2().await;
    h.opts.busy_retry = Duration::from_millis(100);
    commit(
        &h.git,
        &dir1.join("src"),
        "w2.txt",
        "w1's own\n",
        "w1 unpushed",
    );
    let (tx, j) = start_w1(&h).await;
    let b = back(&h);
    paused_until("blocked told", || blocked_told(&h) == 1).await;
    let held = turn_lock_paused(&dir1).await;
    paused_until("busy", || {
        !h.bus
            .sent_containing("still holds the turn lock of demo#55")
            .is_empty()
    })
    .await;
    drop(held);
    settle(Duration::from_millis(2000)).await;
    assert_eq!(blocked_told(&h), 1, "told once");
    assert!(h.bus.events(b).is_empty(), "held: {:?}", h.bus.events(b));
    stop_paused(tx, j).await;
}

/// r5 on PR 94: `closed` with w2's own branch ref locked; the owed removal is tried again
/// and refused again; the ref is freed and the task is assigned to w2 again before the next
/// try. The assignment runs in a tree made anew, not in the partial one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_assignment_after_a_refused_branch_deletion_runs() {
    let Moved {
        mut h,
        branch,
        dir1,
        ..
    } = moved_to_w2().await;
    h.opts.cleanup_retry = Duration::from_millis(300);
    let ref_lock = h
        .root
        .join(format!("work/clones/demo/refs/heads/{branch}@w2.lock"));
    std::fs::create_dir_all(ref_lock.parent().unwrap()).unwrap();
    std::fs::write(&ref_lock, "").unwrap();
    let owed = h.root.join("data/bridge/cleanup/w2.json");
    let tries = || {
        std::fs::read_to_string(&owed)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| {
                v.as_array()?
                    .iter()
                    .find(|o| o["issue"] == 55)?
                    .get("tries")?
                    .as_u64()
            })
    };
    let calls = h.calls("codex").len();
    let (tx, j) = h.start(&["w2"]);
    let c = h.bus.push(
        "w2",
        note(Kind::Closed, "w2", 55, "[claude] Closed: demo#55"),
    );
    eventually("closed acked", || h.bus.events(c) == [Ev::Ack]).await;
    let done = h.bus.sent_containing("Cleanup: demo#55 on build-1/w2");
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(
        done[0].body.contains("deleting local branch"),
        "{}",
        done[0].body
    );
    eventually("the owed removal tried again", || {
        tries().is_some_and(|n| n >= 2)
    })
    .await;
    // r6 on PR 94: w1 pushes another commit before the reassignment; w2 runs on it.
    let src1 = dir1.join("src");
    h.git.run(&src1, ["fetch", "--quiet", "origin"]).unwrap();
    h.git
        .run(
            &src1,
            ["merge", "--ff-only", "--quiet", &format!("origin/{branch}")],
        )
        .unwrap();
    let later = commit(&h.git, &src1, "later.txt", "later\n", "w1 later");
    push(&h, &src1, &branch);
    std::fs::remove_file(&ref_lock).unwrap();
    let mut a = note(Kind::Assign, "w2", 55, "[claude] Assign: demo#55 Keep it");
    a.class = Some(TaskClass::Simple);
    let a = h.bus.push("w2", a);
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), calls + 1, "the turn ran");
    let src = h.work().join("w2/demo-55/src");
    assert_eq!(status(&h, &src), "");
    assert_eq!(
        h.git
            .run(&src, ["branch", "--show-current"])
            .unwrap()
            .trim(),
        format!("{branch}@w2")
    );
    assert_eq!(head(&h, &src), later, "the pushed head");
    stop(tx, j).await;
}

/// r6 on PR 94: `closed` while the record cannot be set aside (a directory in its way):
/// the removal stops with the tree whole, and a reassignment once it is cleared runs there.
#[tokio::test(start_paused = true)]
async fn an_assignment_after_a_blocked_record_rename_runs() {
    let Moved { mut h, .. } = moved_to_w2().await;
    h.opts.cleanup_retry = Duration::from_millis(300);
    let dir2 = h.work().join("w2/demo-55");
    let obstruction = dir2.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let calls = h.calls("codex").len();
    let (tx, j) = h.start(&["w2"]);
    let c = h.bus.push(
        "w2",
        note(Kind::Closed, "w2", 55, "[claude] Closed: demo#55"),
    );
    paused_until("closed acked", || h.bus.events(c) == [Ev::Ack]).await;
    assert_eq!(
        h.bus
            .sent_containing("Cleanup: demo#55 on build-1/w2")
            .len(),
        1
    );
    settle(Duration::from_millis(700)).await;
    assert!(dir2.join("src/.git").exists(), "the checkout stays");
    std::fs::remove_dir_all(&obstruction).unwrap();
    let mut a = note(Kind::Assign, "w2", 55, "[claude] Assign: demo#55 Keep it");
    a.class = Some(TaskClass::Simple);
    let a = h.bus.push("w2", a);
    paused_until("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), calls + 1, "the turn ran");
    assert_eq!(status(&h, &dir2.join("src")), "");
    stop_paused(tx, j).await;
}

/// An ordinary next turn restores a detached checkout even when the registered local
/// branch was moved to a different pushed history (#1442).
#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn detached_recovery_delivers_the_next_turn() {
    let Moved {
        h,
        branch,
        dir1,
        theirs,
        ..
    } = moved_to_w2().await;
    let src1 = dir1.join("src");
    h.git.run(&src1, ["switch", "--detach", "HEAD"]).unwrap();
    let moved = commit(&h.git, &src1, "other", "other", "other task");
    h.git.run(&src1, ["branch", "-f", &branch, &moved]).unwrap();
    // Both commits are reachable from a different pushed branch. The moved local tip
    // is an ancestor, not itself an advertised tip.
    commit(&h.git, &src1, "later", "later", "later work");
    push(&h, &src1, "other-task");
    let calls = h.calls("codex").len();
    let (tx, j) = start_w1(&h).await;
    let q = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 55, "[claude] Question: still there?"),
    );
    paused_until("restored turn acked", || h.bus.events(q) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), calls + 1);
    assert_eq!(blocked_told(&h), 0);
    assert_eq!(
        h.git
            .run(&src1, ["symbolic-ref", "--short", "HEAD"])
            .unwrap()
            .trim(),
        branch
    );
    assert_eq!(head(&h, &src1), theirs);
    assert_eq!(status(&h, &src1), "");
    stop_paused(tx, j).await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test(start_paused = true)]
async fn detached_recovery_holds_and_reports_each_unsafe_tree() {
    for reason in [
        "untracked",
        "HEAD has unpushed work",
        "local branch has unpushed work",
    ] {
        let Moved {
            mut h,
            branch,
            dir1,
            theirs,
            ..
        } = moved_to_w2().await;
        let src = dir1.join("src");
        h.git.run(&src, ["switch", "--detach", "HEAD"]).unwrap();
        match reason {
            "untracked" => std::fs::write(src.join("unsaved"), "keep").unwrap(),
            "HEAD has unpushed work" => {
                commit(&h.git, &src, "private", "keep", "private");
                // The shared clone retains this tracking ref after upstream deletion.
                push(&h, &src, "expired");
                h.git
                    .run(&h.seed, ["push", "origin", "--delete", "expired"])
                    .unwrap();
            }
            _ => {
                let local = commit(&h.git, &src, "private", "keep", "local only");
                h.git.run(&src, ["branch", "-f", &branch, &local]).unwrap();
                h.git.run(&src, ["switch", "--detach", &theirs]).unwrap();
            }
        }
        let before = (head(&h, &src), status(&h, &src));
        let local = || {
            h.git
                .run(&src, ["rev-parse", &format!("refs/heads/{branch}")])
                .unwrap()
        };
        let old_local = local();
        let calls = h.calls("codex").len();
        h.opts.prep_retry = Duration::from_secs(3600);
        let (tx, j) = start_w1(&h).await;
        let q = h
            .bus
            .push("w1", note(Kind::Question, "w1", 55, "Continue?"));
        paused_until("first attempt reports the fault", || blocked_told(&h) == 1).await;
        let fault = h
            .bus
            .sent()
            .into_iter()
            .find(|n| n.kind == Kind::Blocked)
            .unwrap();
        assert_eq!(fault.recipient, h.cfg.controller().unwrap());
        assert!(
            fault.body.contains("fleet-health fault")
                && fault.body.contains("demo-55")
                && fault.body.contains(reason),
            "{}",
            fault.body
        );
        assert!(h.bus.events(q).is_empty());
        assert_eq!(h.calls("codex").len(), calls);
        assert_eq!((head(&h, &src), status(&h, &src)), before);
        assert_eq!(local(), old_local);
        assert_eq!(
            h.git
                .output(&src, ["symbolic-ref", "-q", "HEAD"])
                .unwrap()
                .code,
            Some(1)
        );
        stop_paused(tx, j).await;
    }
}

/// hgl-ai#1895: a reassignment that starts in a retained tree records `assign_seq` separately
/// from `handoff_seq`. Even when a coalesced sendback advances `handoff_seq` before the turn
/// is interrupted mid-turn, restarting redelivers both notes and runs the assignment again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_reassignment_in_a_retained_tree_runs_again() {
    use tokio::io::AsyncReadExt;

    let mut h = harness();
    let nak_delay = Duration::from_millis(50);
    h.opts.nak_delay = nak_delay;
    h.opts.shutdown_grace = Duration::from_millis(50);
    h.opts.kill_grace = Duration::from_millis(50);
    h.opts.cleanup_retry = Duration::from_secs(3600);
    let started_fifo = h.calls.join("started.fifo");
    let hold_fifo = h.calls.join("midturn.fifo");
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
    let assign = note(
        Kind::Assign,
        "w1",
        895,
        "[claude] Assign: demo#895 Retained",
    );
    let (tx, j) = h.start(&["w1"]);
    let a1 = h.bus.push("w1", assign.clone());
    h.bus.wait_until(|| h.bus.events(a1) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);

    let dir = h.work().join("w1/demo-895");
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let l2 = h.bus.push("w1", landed_for(&h, "w1", 895, false));
    h.bus.wait_until(|| h.bus.events(l2) == [Ev::Ack]).await;
    assert!(dir.exists());
    assert!(!h.bus.sent_containing("Cleanup: demo#895").is_empty());

    // Stop cleanly so assign 3 and coalesced sendback 4 enter one grouped turn in the
    // retained tree, advancing `handoff_seq` to 4 while keeping `assign_seq = 3`.
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    std::fs::remove_dir_all(&obstruction).unwrap();

    let mut started_rx = tokio::net::unix::pipe::OpenOptions::new()
        .open_receiver(&started_fifo)
        .unwrap();
    let a3 = h.bus.push("w1", assign);
    let sb4 = h.bus.push(
        "w1",
        note(Kind::Sendback, "w1", 895, "[claude] Sent back: demo#895"),
    );
    let (tx, j) = h.start(&["w1"]);
    let mut byte = [0u8; 1];
    started_rx.read_exact(&mut byte).await.unwrap();
    let task_file = hgl_ai_tree::read_task(&dir).unwrap();
    assert_eq!(task_file.seq, Some(a1));
    assert_eq!(task_file.assign_seq, Some(a3));
    assert_eq!(task_file.handoff_seq, Some(sb4));
    assert_eq!(task_file.assign_done_seq, Some(a1));

    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    assert_eq!(h.bus.events(a3), [Ev::Nak(nak_delay)]);
    assert_eq!(h.bus.events(sb4), [Ev::Nak(nak_delay)]);

    // Wait for both independent NAK timers to re-queue so restart replays one grouped turn.
    h.bus.wait_until(|| h.bus.queued("w1") == 2).await;

    // Restart: the redelivered assignment and sendback both complete without dropping a3.
    let (tx, j) = h.start(&["w1"]);
    h.bus
        .wait_until(|| {
            h.bus.events(a3) == [Ev::Nak(nak_delay), Ev::Ack]
                && h.bus.events(sb4) == [Ev::Nak(nak_delay), Ev::Ack]
        })
        .await;
    assert_eq!(h.calls("codex").len(), 3, "grouped turn ran again");
    assert!(
        h.bus
            .sent_containing("dropped duplicate `assign`")
            .is_empty(),
        "must not drop its own assignment"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(a3)
    );
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-895"].assign_done_seq,
        Some(a3)
    );
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
}

/// hgl-ai#1895 (r22 P2): a replayed `closed`/`landed` whose removal and `ended_put` failed
/// leaves the retained tree alone once a newer assignment completes in it.
#[tokio::test(start_paused = true)]
async fn a_replayed_end_leaves_a_completed_reassignment_in_a_retained_tree_alone() {
    let mut h = harness();
    h.opts.hub_retry = Duration::from_millis(200);
    h.opts.cleanup_retry = Duration::from_secs(3600);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));

    let assign = note(Kind::Assign, "w1", 896, "[claude] Assign: demo#896 Reuse");
    let (tx, j) = h.start(&["w1"]);
    let a1 = h.bus.push("w1", assign.clone());
    h.bus.wait_until(|| h.bus.events(a1) == [Ev::Ack]).await;

    let dir = h.work().join("w1/demo-896");
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    h.bus.ended_down(false, true);
    let l2 = h.bus.push("w1", landed_for(&h, "w1", 896, false));
    h.bus
        .wait_until(|| !h.bus.sent_containing("Cleanup: demo#896").is_empty())
        .await;
    assert!(
        h.bus.events(l2).is_empty(),
        "l2 stays deferred while ended_put is down"
    );

    std::fs::remove_dir_all(&obstruction).unwrap();
    let a3 = h.bus.push("w1", assign);
    h.bus
        .until("reassignment registered", || {
            h.bus
                .trees()
                .get("build-1.w1.demo-896")
                .is_some_and(|r| r.assign_done_seq == Some(a3))
        })
        .await;
    assert!(
        h.bus.events(a3).is_empty(),
        "completion write is still down"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(a3)
    );

    h.bus.ended_down(false, false);
    h.bus
        .wait_until(|| h.bus.events(l2) == [Ev::Ack] && h.bus.events(a3) == [Ev::Ack])
        .await;
    assert!(
        dir.exists(),
        "completed reassignment tree must not be removed by older end"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(a3)
    );
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-896"].assign_done_seq,
        Some(a3)
    );
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
}

/// hgl-ai#1895 (r5 P2): after an interrupted grouped reassignment (`assign 3` + `sendback 4`)
/// in a retained tree, if `sendback 4` starts alone on restart while `assign 3` arrives while
/// that turn is running, `assign 3` must be deferred and complete after `sendback 4` finishes.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_reassignment_in_a_retained_tree_runs_after_a_solo_followup() {
    use tokio::io::AsyncReadExt;

    let mut h = harness();
    let nak_delay = Duration::from_millis(50);
    h.opts.nak_delay = nak_delay;
    h.opts.hub_retry = Duration::from_millis(60);
    h.opts.in_progress_every = Duration::from_millis(40);
    h.opts.shutdown_grace = Duration::from_millis(50);
    h.opts.kill_grace = Duration::from_millis(50);
    h.opts.cleanup_retry = Duration::from_secs(3600);
    let s2_fifo = h.calls.join("s2.fifo");
    let h2_fifo = h.calls.join("h2.fifo");
    let s3_fifo = h.calls.join("s3.fifo");
    let h3_fifo = h.calls.join("h3.fifo");
    for p in [&s2_fifo, &h2_fifo, &s3_fifo, &h3_fifo] {
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: NUL-terminated path inside our test's temporary directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }
    h.script(
        "codex",
        &format!(
            "if [ \"$n\" -eq 2 ]; then printf 'x' > '{s2}'; read -r _ < '{h2}'; fi\nif [ \"$n\" -eq 3 ]; then printf 'x' > '{s3}'; read -r _ < '{h3}'; fi\ncat '{f}'",
            s2 = s2_fifo.display(),
            h2 = h2_fifo.display(),
            s3 = s3_fifo.display(),
            h3 = h3_fifo.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let assign = note(
        Kind::Assign,
        "w1",
        897,
        "[claude] Assign: demo#897 Retained Solo Followup",
    );
    let (tx, j) = h.start(&["w1"]);
    let a1 = h.bus.push("w1", assign.clone());
    h.bus.wait_until(|| h.bus.events(a1) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1);

    let dir = h.work().join("w1/demo-897");
    let obstruction = dir.join(hgl_ai_tree::REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    let l2 = h.bus.push("w1", landed_for(&h, "w1", 897, false));
    h.bus.wait_until(|| h.bus.events(l2) == [Ev::Ack]).await;
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    std::fs::remove_dir_all(&obstruction).unwrap();

    // Group assign 3 and sendback 4 cleanly, then interrupt mid-turn.
    let mut s2_rx = tokio::net::unix::pipe::OpenOptions::new()
        .open_receiver(&s2_fifo)
        .unwrap();
    let a3 = h.bus.push("w1", assign.clone());
    let sb4 = h.bus.push(
        "w1",
        note(Kind::Sendback, "w1", 897, "[claude] Sent back: demo#897"),
    );
    let (tx, j) = h.start(&["w1"]);
    let mut byte = [0u8; 1];
    s2_rx.read_exact(&mut byte).await.unwrap();
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
    assert_eq!(h.bus.events(a3), [Ev::Nak(nak_delay)]);
    assert_eq!(h.bus.events(sb4), [Ev::Nak(nak_delay)]);

    // Let sendback 4 start alone on restart while assign 3 stays delayed out of the queue.
    h.bus.wait_until(|| h.bus.queued("w1") == 2).await;
    assert!(h.bus.drop_queued("w1", a3));

    let mut s3_rx = tokio::net::unix::pipe::OpenOptions::new()
        .open_receiver(&s3_fifo)
        .unwrap();
    let (tx, j) = h.start(&["w1"]);
    s3_rx.read_exact(&mut byte).await.unwrap();

    // Deliver assign 3 while solo sendback 4 is held open (`Running.start == sb4`).
    let before = h.bus.progress_count(a3);
    h.bus.redeliver("w1", a3, assign);
    h.bus
        .wait_until(|| h.bus.progress_count(a3) > before || h.bus.events(a3).contains(&Ev::Ack))
        .await;
    assert!(
        !h.bus.events(a3).contains(&Ev::Ack),
        "assign 3 must defer while solo sendback 4 runs: {:?}",
        h.bus.events(a3)
    );

    // Release sendback 4; deferred assign 3 then runs and completes.
    tokio::task::spawn_blocking({
        let p = h3_fifo.clone();
        move || std::fs::write(&p, b"\n")
    })
    .await
    .unwrap()
    .unwrap();

    h.bus
        .wait_until(|| {
            h.bus.events(a3).last() == Some(&Ev::Ack)
                && h.bus.events(sb4) == [Ev::Nak(nak_delay), Ev::Ack]
        })
        .await;
    assert_eq!(
        h.calls("codex").len(),
        4,
        "solo sendback and deferred assign both ran"
    );
    assert!(
        h.bus
            .sent_containing("dropped duplicate `assign`")
            .is_empty(),
        "must not drop its own assignment"
    );
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().assign_done_seq,
        Some(a3)
    );
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-897"].assign_done_seq,
        Some(a3)
    );
    tx.send(RunState::Shutdown).unwrap();
    j.await.unwrap().unwrap();
}
