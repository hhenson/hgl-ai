//! Commits and pushes against a local bare "remote" (no network). Pushes are counted by a
//! `git` wrapper that logs each `push` it runs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use super::*;
use crate::testing::{commit, git, remote};
use crate::{Create, Layout, Seat, TaskKey, Trees};

struct Env {
    _dir: tempfile::TempDir,
    git: crate::Git,
    seed: PathBuf,
    pushes: PathBuf,
    trees: Trees,
    dir: PathBuf,
    file: TaskFile,
}

fn rules() -> Rules {
    let cfg = hgl_ai_config::Config::new("build-1");
    let mut r = Rules::new(&cfg).unwrap();
    r.max_file_bytes = 64;
    r
}

fn stamp() -> Stamp {
    Stamp {
        seat: "w1".into(),
        family: "claude".into(),
        model: "claude-opus-5-5".into(),
    }
}

/// A task tree of `demo#7` on a new branch, its turn stamped.
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut git = git(&root);
    for (k, v) in [
        ("GIT_AUTHOR_NAME", "bot"),
        ("GIT_AUTHOR_EMAIL", "bot@example.invalid"),
        ("GIT_COMMITTER_NAME", "bot"),
        ("GIT_COMMITTER_EMAIL", "bot@example.invalid"),
    ] {
        git.env.push((k.into(), v.into()));
    }
    let (_bare, seed) = remote(&git, &root, "demo");
    let pushes = root.join("pushes.log");
    let wrapper = root.join("git-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = push ] && echo push >> '{}' && break; done\nexec git \"$@\"\n",
            pushes.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut counted = git.clone();
    counted.program = wrapper;
    let github = hgl_ai_config::Github {
        clone_url: format!("{}/{{repo}}.git", root.display()),
        ..hgl_ai_config::Github::default()
    };
    let trees = Trees::with(
        Layout::new(root.join("work")).unwrap(),
        "build-1",
        &github,
        counted,
    );
    let task = TaskKey {
        repo: "demo".into(),
        issue: 7,
    };
    let made = trees
        .create(
            &Seat::new("w1").unwrap(),
            &task,
            &Create::Implement {
                title: "Work steps".into(),
                base: None,
            },
        )
        .unwrap();
    trees.work_begin(&made.dir, stamp()).unwrap();
    Env {
        _dir: dir,
        git,
        seed,
        pushes,
        trees,
        dir: made.dir,
        file: made.file,
    }
}

impl Env {
    fn src(&self) -> PathBuf {
        self.dir.join("src")
    }
    fn branch(&self) -> &str {
        self.file.branch.as_deref().unwrap()
    }
    fn pushes(&self) -> usize {
        std::fs::read_to_string(&self.pushes)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
    fn write(&self, name: &str, text: &str) {
        let p = self.src().join(name);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(p, text).unwrap();
    }
    fn head(&self) -> String {
        self.rev(&self.src(), "HEAD")
    }
    fn rev(&self, at: &Path, rev: &str) -> String {
        self.git.run(at, ["rev-parse", rev]).unwrap().trim().into()
    }
    /// Origin's branch, read from the seed checkout.
    fn origin(&self) -> Option<String> {
        let out = self
            .git
            .run(
                &self.seed,
                [
                    "ls-remote",
                    "origin",
                    &format!("refs/heads/{}", self.branch()),
                ],
            )
            .unwrap();
        out.split_whitespace().next().map(str::to_string)
    }
    fn status(&self) -> String {
        self.git
            .run(&self.src(), ["status", "--porcelain"])
            .unwrap()
    }
    fn turn_end(&self) -> std::result::Result<Done, Refused> {
        self.trees
            .work_turn_end(&self.dir, &self.file, &rules())
            .unwrap()
    }
    fn checkpoint(&self, msg: &str) -> std::result::Result<Done, Refused> {
        self.trees
            .work_checkpoint(&self.dir, &self.file, msg, &rules())
            .unwrap()
    }
    fn record(&self) -> WorkRecord {
        read_work(&self.dir).unwrap()
    }
}

#[test]
fn turn_end_commits_what_is_left_as_wip_and_pushes() {
    let e = env();
    e.write("a.txt", "one\n");
    let done = e.turn_end().unwrap();
    assert!(done.pushed);
    assert_eq!(done.commit.as_deref(), Some(done.head.as_str()));
    assert_eq!(e.origin().as_deref(), Some(done.head.as_str()));
    let msg = e.git.run(&e.src(), ["log", "-1", "--format=%B"]).unwrap();
    assert!(msg.starts_with("wip: demo#7 turn end (w1)\n"), "{msg}");
    assert!(
        msg.contains(
            "Hgl-Ai-Seat: w1\nHgl-Ai-Model: claude/claude-opus-5-5\nHgl-Ai-Task: demo#7\n"
        ),
        "{msg}"
    );
    assert_eq!(e.status(), "");
    let rec = e.record();
    assert_eq!(rec.pushed.as_deref(), Some(done.head.as_str()));
    assert_eq!((rec.pending, rec.held), (None, None));
    // A clean tree at origin's head: no commit, no push.
    let again = e.turn_end().unwrap();
    assert_eq!((again.commit, again.pushed), (None, false));
    assert_eq!(e.pushes(), 1);
}

#[test]
fn a_checkpoint_needs_a_message_and_stamps_its_own_trailers() {
    let e = env();
    e.write("a.txt", "one\n");
    for empty in ["", "  \n\n", "Hgl-Ai-Seat: someone-else\n"] {
        assert_eq!(
            e.checkpoint(empty),
            Err(Refused::Message("the message is empty".into()))
        );
    }
    assert_eq!(e.pushes(), 0);
    let done = e
        .checkpoint("Add a\n\nBody.\nhgl-ai-seat: forged\nHgl-Ai-Task: other#1\n")
        .unwrap();
    assert!(done.pushed);
    let msg = e.git.run(&e.src(), ["log", "-1", "--format=%B"]).unwrap();
    assert_eq!(
        msg.trim_end(),
        "Add a\n\nBody.\n\nHgl-Ai-Seat: w1\nHgl-Ai-Model: claude/claude-opus-5-5\nHgl-Ai-Task: demo#7"
    );
}

#[test]
fn hygiene_and_size_hits_are_refused_by_line_and_the_index_is_left_as_it_was() {
    let e = env();
    // Built at run time so this source holds no local path.
    let local = format!("const P: &str = \"/{}/{}\";\n", "Users", "someone");
    e.write("ok.txt", "fine\n");
    e.write("src/lib.rs", &format!("// one\n{local}"));
    e.git.run(&e.src(), ["add", "ok.txt"]).unwrap();
    let staged = e.status();
    let before = e.head();
    match e.checkpoint("Add lib").unwrap_err() {
        Refused::Hygiene(n) => assert_eq!(n.items, vec!["src/lib.rs:2".to_string()]),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.status(), staged, "the index is put back");
    assert_eq!(e.head(), before);
    std::fs::remove_file(e.src().join("src/lib.rs")).unwrap();
    e.write("x.orig", "left over\n");
    match e.turn_end().unwrap_err() {
        Refused::Hygiene(n) => assert_eq!(n.items, vec!["x.orig".to_string()]),
        other => panic!("{other:?}"),
    }
    let held = e.record().held.unwrap();
    assert!(
        held.contains("hygiene") && held.contains("x.orig"),
        "{held}"
    );
    std::fs::remove_file(e.src().join("x.orig")).unwrap();
    e.write("big.bin", &"x".repeat(65));
    match e.turn_end().unwrap_err() {
        Refused::Size(n) => assert_eq!(n.items, vec!["big.bin (65 bytes)".to_string()]),
        other => panic!("{other:?}"),
    }
    std::fs::remove_file(e.src().join("big.bin")).unwrap();
    assert!(e.turn_end().unwrap().pushed);
    assert_eq!(
        e.record().held,
        None,
        "a step that works clears what was held"
    );
    assert_eq!(e.pushes(), 1);
}

#[test]
fn many_hits_are_bounded_and_escaped() {
    let e = env();
    for i in 0..13 {
        e.write(&format!("f{i}\u{1b}.orig"), "x\n");
    }
    match e.turn_end().unwrap_err() {
        Refused::Hygiene(n) => {
            assert_eq!((n.items.len(), n.omitted), (10, 3));
            assert!(n.items.iter().all(|i| !i.contains('\u{1b}')), "{n:?}");
            assert!(n.to_string().ends_with(", and 3 more"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn unresolved_conflicts_and_their_markers_are_refused() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", "-b", "side"])
        .unwrap();
    e.write("c.txt", "side\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "side"])
        .unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    e.write("c.txt", "ours\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "ours"])
        .unwrap();
    assert!(!e.git.output(&src, ["merge", "side"]).unwrap().ok);
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => assert_eq!(n.items, vec!["c.txt".to_string()]),
        other => panic!("{other:?}"),
    }
    // Marked resolved with its markers still in: refused by line.
    e.git.run(&src, ["add", "c.txt"]).unwrap();
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => {
            assert_eq!(n.items, vec!["c.txt:1".to_string(), "c.txt:5".to_string()])
        }
        other => panic!("{other:?}"),
    }
    let pushed = e.pushes();
    // Resolved: the checkpoint is the merge commit, holding only the resolution.
    e.write("c.txt", "both\n");
    let done = e.checkpoint("Merge side").unwrap();
    let parents = e
        .git
        .run(&src, ["rev-list", "--parents", "-n1", "HEAD"])
        .unwrap();
    assert_eq!(parents.split_whitespace().count(), 3, "a merge commit");
    assert!(done.pushed);
    assert_eq!(e.pushes(), pushed + 1);
}

#[test]
fn a_detached_head_another_branch_or_an_operation_in_progress_is_blocked() {
    let e = env();
    let src = e.src();
    e.write("a.txt", "one\n");
    e.git
        .run(&src, ["checkout", "--quiet", "--detach"])
        .unwrap();
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("detached"), "{why}"),
        other => panic!("{other:?}"),
    }
    e.git
        .run(&src, ["checkout", "--quiet", "-b", "other"])
        .unwrap();
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("branch other"), "{why}"),
        other => panic!("{other:?}"),
    }
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    let git_dir = e.trees.git.checkout_git_dir(&src).unwrap().unwrap();
    std::fs::write(git_dir.join("CHERRY_PICK_HEAD"), e.head()).unwrap();
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert_eq!(why, "a cherry-pick is in progress"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.pushes(), 0);
    assert_eq!(e.origin(), None);
}

#[test]
fn the_agents_own_commits_are_adopted_and_its_own_push_is_not_repeated() {
    let e = env();
    let src = e.src();
    let own = commit(&e.git, &src, "a.txt", "one\n", "agent commit");
    let done = e.turn_end().unwrap();
    assert_eq!(
        (done.commit, done.head.as_str(), done.pushed),
        (None, own.as_str(), true)
    );
    // An old-skill turn that pushed itself (#399): no second push.
    let own = commit(&e.git, &src, "b.txt", "two\n", "agent commit 2");
    e.git
        .run(
            &src,
            ["push", "--quiet", "origin", &format!("HEAD:{}", e.branch())],
        )
        .unwrap();
    let before = e.pushes();
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (own.as_str(), false));
    assert_eq!(e.pushes(), before);
    assert_eq!(e.record().pushed.as_deref(), Some(own.as_str()));
}

/// PC-10: a bridge stopped between its commit and its push finishes once.
#[test]
fn a_step_stopped_between_commit_and_push_pushes_once() {
    let e = env();
    e.write("a.txt", "one\n");
    let made = e
        .trees
        .work_step(&e.dir, &e.file, None, &rules(), Until::Commit)
        .unwrap()
        .unwrap();
    let commit = made.commit.clone().unwrap();
    assert_eq!(e.record().pending.as_deref(), Some(commit.as_str()));
    assert_eq!((e.pushes(), e.origin()), (0, None));
    // The restarted bridge's next step: no second commit, one push.
    let done = e.turn_end().unwrap();
    assert_eq!(
        (done.commit, done.head.as_str(), done.pushed),
        (None, commit.as_str(), true)
    );
    assert_eq!(e.pushes(), 1);
    assert_eq!(e.record().pending, None);
    // Stopped after the push and before the record: origin has it, nothing is pushed again.
    let mut rec = e.record();
    rec.pending = Some(commit.clone());
    write_work(&e.dir, &rec).unwrap();
    let done = e.turn_end().unwrap();
    assert_eq!((done.commit, done.pushed), (None, false));
    assert_eq!(e.pushes(), 1);
    assert_eq!(e.record().pending, None);
}

/// PC-11: two checkpoints at once make one commit and one push.
#[test]
fn two_checkpoints_race_to_one_commit_and_one_push() {
    let e = Arc::new(env());
    let start = e.head();
    e.write("a.txt", "one\n");
    e.write("b.txt", "two\n");
    let gate = Arc::new(Barrier::new(2));
    let runs: Vec<_> = ["First", "Second"]
        .into_iter()
        .map(|m| {
            let (e, gate) = (e.clone(), gate.clone());
            std::thread::spawn(move || {
                gate.wait();
                e.checkpoint(m).unwrap()
            })
        })
        .collect();
    let done: Vec<Done> = runs.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        done.iter().filter(|d| d.commit.is_some()).count(),
        1,
        "{done:?}"
    );
    assert_eq!(done[0].head, done[1].head);
    let count = e
        .git
        .run(&e.src(), ["rev-list", "--count", &format!("{start}..HEAD")])
        .unwrap();
    assert_eq!(count.trim(), "1");
    assert_eq!(e.pushes(), 1);
    assert_eq!(e.origin().as_deref(), Some(done[0].head.as_str()));
}

#[test]
fn a_refused_push_keeps_the_commit_local_and_names_both_commits() {
    let e = env();
    e.write("a.txt", "one\n");
    let first = e.turn_end().unwrap().head;
    // Someone else moves origin's branch.
    e.git
        .run(&e.seed, ["fetch", "--quiet", "origin", e.branch()])
        .unwrap();
    e.git
        .run(
            &e.seed,
            ["checkout", "--quiet", "-b", "moved", "FETCH_HEAD"],
        )
        .unwrap();
    let theirs = commit(&e.git, &e.seed, "theirs.txt", "x\n", "theirs");
    e.git
        .run(
            &e.seed,
            [
                "push",
                "--quiet",
                "origin",
                &format!("moved:{}", e.branch()),
            ],
        )
        .unwrap();
    e.write("b.txt", "two\n");
    match e.turn_end().unwrap_err() {
        Refused::Push { local, remote, .. } => {
            assert_eq!(local, e.head());
            assert_ne!(local, first);
            assert_eq!(remote.as_deref(), Some(theirs.as_str()));
        }
        other => panic!("{other:?}"),
    }
    let held = e.record().held.unwrap();
    assert!(held.contains(&e.head()) && held.contains(&theirs), "{held}");
    assert_eq!(e.origin().as_deref(), Some(theirs.as_str()));
    assert_eq!(e.status(), "", "the commit was made");
}

#[test]
fn rewritten_history_is_blocked_and_never_forced() {
    let e = env();
    e.write("a.txt", "one\n");
    let pushed = e.turn_end().unwrap().head;
    e.git
        .run(&e.src(), ["reset", "--quiet", "--hard", &e.file.start])
        .unwrap();
    e.write("b.txt", "two\n");
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(
            why.starts_with("history rewritten") && why.contains(&pushed),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.origin().as_deref(), Some(pushed.as_str()));
    assert_eq!(e.pushes(), 1);
}

#[test]
fn no_stamp_no_commit() {
    let e = env();
    std::fs::remove_file(e.dir.join(WORK_FILE)).unwrap();
    e.write("a.txt", "one\n");
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("no turn stamp"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.pushes(), 0);
}

#[test]
fn status_reports_branch_heads_and_changed_files() {
    let e = env();
    let s = e.trees.work_status(&e.dir, &e.file).unwrap();
    assert_eq!(s.on.as_deref(), Some(e.branch()));
    assert_eq!((s.head, s.pushed, s.operation), (e.head(), Ok(None), None));
    assert!(s.changed.is_empty());
    e.write("a.txt", "one\n");
    let done = e.checkpoint("A").unwrap();
    e.write("b.txt", "two\n");
    let s = e.trees.work_status(&e.dir, &e.file).unwrap();
    assert_eq!(s.pushed, Ok(Some(done.head)));
    assert_eq!(s.changed.items, vec!["?? b.txt".to_string()]);
}

#[test]
fn added_lines_are_numbered_in_the_new_file() {
    let diff = "diff --git a b\n--- a.txt\n+++ a.txt\n@@ -1 +1,2 @@\n-old\n+new\n+++x\n@@ -5,0 +7 @@\n+seven\n--- b\n+++ b\n@@ -0,0 +1 @@\n+b1\n";
    let got: Vec<_> = added_lines(diff)
        .into_iter()
        .map(|(p, l, t)| format!("{p}:{l}:{t}"))
        .collect();
    assert_eq!(
        got,
        ["a.txt:1:new", "a.txt:2:++x", "a.txt:7:seven", "b:1:b1"]
    );
}
