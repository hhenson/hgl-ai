//! Commits and pushes against a local bare "remote" (no network). Pushes are counted by a
//! `git` wrapper that logs each `push` it runs, and fails pushes while `<root>/push-off`
//! exists and `ls-remote` while `<root>/remote-off` does. `<root>/on-diff`, when present,
//! runs once at the step's `diff --cached --quiet`: another process acting mid-step.
//! `<root>/ancestry-off` fails the next `merge-base` once.
//! `<root>/at-<arg>` runs once before the step's next git with that argument.

#[cfg(feature = "integration")]
use std::path::{Path, PathBuf};
#[cfg(feature = "integration")]
use std::sync::{Arc, Barrier};

/// hgl-ai#907: the private index a step stages into keeps the index's timestamp. Git
/// content-checks entries written in the same tick as the index; a copy stamped "now"
/// drops every entry from that check, and a change that leaves the size unchanged (made
/// within the timestamp's granularity) is then missed by `git add`.
#[test]
fn a_staged_copy_keeps_the_index_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("index");
    std::fs::write(&index, b"DIRC stub").unwrap();
    let to = dir.path().join("staged");
    staging_copy(dir.path(), &to).unwrap();
    let stamp = std::fs::metadata(&index).unwrap().modified().unwrap();
    assert_eq!(std::fs::metadata(&to).unwrap().modified().unwrap(), stamp);
}

use super::*;
#[cfg(feature = "integration")]
use crate::Trees;
#[cfg(feature = "integration")]
use crate::testing::{commit, git, remote};

/// Run an async step to its end from a plain test thread.
#[cfg(feature = "integration")]
trait Now: Future + Sized {
    fn now(self) -> Self::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(self)
    }
}
#[cfg(feature = "integration")]
impl<F: Future> Now for F {}

#[cfg(feature = "integration")]
struct Env {
    _dir: tempfile::TempDir,
    git: crate::Git,
    seed: PathBuf,
    pushes: PathBuf,
    root: PathBuf,
    trees: Trees,
    dir: PathBuf,
    file: TaskFile,
}

#[cfg(feature = "integration")]
fn rules() -> Rules {
    let mut r = Rules::new().unwrap();
    r.max_file_bytes = 64;
    r
}

#[cfg(feature = "integration")]
fn stamp() -> Stamp {
    Stamp {
        seat: "w1".into(),
        family: "claude".into(),
        model: "claude-opus-5-5".into(),
    }
}

/// Each rule by its name, and the advice breaks none of them.
#[test]
fn every_hygiene_rule_has_a_name_and_the_advice_breaks_none() {
    let rules = Rules::new().unwrap();
    let name = |all: &[Rule], text: &str| {
        let rule = all.iter().find(|r| r.finds.is_match(text));
        rule.map(|r| r.name)
    };
    // Built at run time so this source holds no local path.
    for (path, rule) in [
        (["/", "home/someone"].concat(), "home-path"),
        (["/", "Users/someone"].concat(), "home-path"),
        (["/", "tmp/claude-1"].concat(), "session-path"),
    ] {
        assert_eq!(
            name(&rules.lines, &format!("let p = \"{path}\";")),
            Some(rule)
        );
    }
    for (file, rule) in [
        ("a/__pycache__/b", "cache-file"),
        ("a.pyc", "cache-file"),
        ("target/debug/a", "build-output"),
        ("a.keep/b", "leftover-file"),
        ("a.orig", "leftover-file"),
        ("a.rej", "leftover-file"),
        (".venv/bin/a", "virtual-env"),
        ("a.log", "log-file"),
    ] {
        assert_eq!(name(&rules.files, file), Some(rule), "{file}");
    }
    assert_eq!(name(&rules.lines, HYGIENE), None);
    assert!(!HYGIENE.contains('\n'));
}

#[test]
fn a_refused_commit_is_told_by_rule_file_and_line() {
    let rules = Rules::new().unwrap();
    let mut hits = Hits::default();
    hits.push(&rules.lines[0], "src/report.rs", Some(84));
    hits.push(&rules.files[4], "a.orig", None);
    let event = hits.event("turn-1");
    assert_eq!(event["kind"], "evt.roles.blocked");
    assert_eq!(
        event["body"]["commit_refused"],
        json!({"turn":"turn-1","at":[
            {"rule":"home-path","path":"src/report.rs","line":84},
            {"rule":"leftover-file","path":"a.orig"}]})
    );
    let text = event["body"]["text"].as_str().unwrap();
    assert!(
        text.contains("home-path at src/report.rs:84, leftover-file at a.orig."),
        "{text}"
    );
    assert!(text.contains(HYGIENE), "{text}");
    for _ in 0..MAX_NAMED {
        hits.push(&rules.files[4], "b.orig", None);
    }
    let refused = &hits.event("turn-1")["body"]["commit_refused"];
    assert_eq!(refused["at"].as_array().unwrap().len(), MAX_NAMED);
    assert_eq!(refused["omitted"], 2);
}

/// hgl-ai#4242: `[roles]` with this text, for a step that another git keeps waiting.
fn busy_stop(dir: &std::path::Path, set: &str) -> Stop {
    let file = dir.join("host.toml");
    std::fs::write(&file, format!("[roles]\n{set}\n")).unwrap();
    Stop::new(
        &[
            ("HGL_AI_HOST_FILE".into(), file.into()),
            ("XDG_STATE_HOME".into(), dir.into()),
        ]
        .into(),
    )
}

#[tokio::test(start_paused = true)]
async fn a_busy_step_is_tried_again_until_the_other_git_ends() {
    let dir = tempfile::tempdir().unwrap();
    let stop = busy_stop(dir.path(), "checkout_git_retry = \"7s\"");
    let start = tokio::time::Instant::now();
    let mut tries = 0;
    let out = while_busy(&stop, async || {
        tries += 1;
        match tries {
            1 => Ok(Err(Refused::Busy("a git is running".into()))),
            2 => Err(TreeError::Busy("the journal is kept".into())),
            _ => Ok(Ok(tries)),
        }
    });
    assert_eq!(out.await.unwrap(), Ok(3));
    assert_eq!(start.elapsed(), Duration::from_secs(14));
}

#[tokio::test(start_paused = true)]
async fn a_busy_step_ends_with_its_limit_or_with_the_turn_and_no_other_refusal_waits() {
    let dir = tempfile::tempdir().unwrap();
    let stop = busy_stop(
        dir.path(),
        "checkout_git = \"5s\"\ncheckout_git_retry = \"2s\"",
    );
    let busy = || Ok(Err::<(), _>(Refused::Busy("a git is running".into())));
    let start = tokio::time::Instant::now();
    let mut tries = 0;
    let out = while_busy(&stop, async || {
        tries += 1;
        busy()
    });
    let why = out.await.unwrap().unwrap_err().to_string();
    assert!(why.contains("[roles] checkout_git is 5s"), "{why}");
    assert_eq!((tries, start.elapsed()), (4, Duration::from_secs(5)));

    // A controller's end does not wait for the limit.
    let out = while_busy(&stop, async || {
        stop.set(true);
        busy()
    });
    let why = out.await.unwrap().unwrap_err().to_string();
    assert_eq!(why, "no commit: a git is running");
    stop.set(false);

    let mut tries = 0;
    let out = while_busy(&stop, async || {
        tries += 1;
        Ok(Err::<(), _>(Refused::Blocked("detached".into())))
    });
    assert_eq!(out.await.unwrap(), Err(Refused::Blocked("detached".into())));
    assert_eq!((tries, start.elapsed()), (1, Duration::from_secs(5)));
}

/// A task tree of `demo#7` on a new branch, its turn stamped.
#[cfg(feature = "integration")]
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
    // Written under a private name and renamed into place: the published path is never
    // open for writing, so an exec cannot meet it mid-write with ETXTBSY (a flake the
    // build saw on a Linux builder under load, hgl-ai#864).
    let published = root.join("git-wrapper.tmp");
    std::fs::write(
        &published,
        format!(
            r#"#!/bin/sh
for a in "$@"; do
  if [ -f "{r}/at-$a" ]; then mv "{r}/at-$a" "{r}/at-$a.run"; sh "{r}/at-$a.run"; break; fi
done
for a in "$@"; do
  case "$a" in
    push) [ -f '{r}/push-off' ] && {{ echo 'fatal: unable to access origin' >&2; exit 128; }}
          echo push >> '{p}'; break;;
    ls-remote) [ -f '{r}/remote-off' ] && {{ echo 'fatal: unable to access origin' >&2; exit 128; }}; break;;
    merge-base) if [ -f '{r}/ancestry-off' ]; then rm '{r}/ancestry-off'; echo 'fatal: bad object' >&2; exit 128; fi; break;;
    --cached) case " $* " in *" --quiet "*) ;; *) break;; esac
      if [ -f '{r}/on-diff' ]; then mv '{r}/on-diff' '{r}/on-diff.run'; sh '{r}/on-diff.run'; fi; break;;
  esac
done
exec git "$@"
"#,
            p = pushes.display(),
            r = root.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&published, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::rename(&published, &wrapper).unwrap();
    let mut counted = git.clone();
    counted.program = wrapper;
    let task = root.join("work/task");
    let src = task.join("src");
    std::fs::create_dir_all(&task).unwrap();
    git.run(&task, ["clone", "--quiet", _bare.to_str().unwrap(), "src"])
        .unwrap();
    git.run(&src, ["checkout", "-qb", "topic"]).unwrap();
    let file = TaskFile {
        repo: "demo".into(),
        issue: 7,
        branch: Some("topic".into()),
        local_branch: None,
        review: false,
        start: git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim().into(),
    };
    let trees = Trees::new(src, counted);
    trees.work_begin(&task, stamp()).unwrap();
    Env {
        _dir: dir,
        git,
        seed,
        pushes,
        root,
        trees,
        dir: task,
        file,
    }
}

#[cfg(feature = "integration")]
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
            .now()
            .unwrap()
    }
    fn checkpoint(&self, msg: &str) -> std::result::Result<Done, Refused> {
        self.trees
            .work_checkpoint(&self.dir, &self.file, msg, &rules())
            .now()
            .unwrap()
    }
    fn record(&self) -> WorkRecord {
        read_work(&self.dir).unwrap()
    }
}

#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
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
        Refused::Hygiene(n) => assert_eq!(n.to_string(), "home-path at src/lib.rs:2"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.status(), staged, "the index is put back");
    assert_eq!(e.head(), before);
    std::fs::remove_file(e.src().join("src/lib.rs")).unwrap();
    e.write("x.orig", "left over\n");
    match e.turn_end().unwrap_err() {
        Refused::Hygiene(n) => assert_eq!(n.to_string(), "leftover-file at x.orig"),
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

#[cfg(feature = "integration")]
#[test]
fn many_hits_are_bounded_and_escaped() {
    let e = env();
    for i in 0..13 {
        e.write(&format!("f{i}\u{1b}.orig"), "x\n");
    }
    match e.turn_end().unwrap_err() {
        Refused::Hygiene(n) => {
            assert_eq!((n.items.len(), n.omitted), (10, 3));
            assert!(n.items.iter().all(|i| !i.path.contains('\u{1b}')), "{n:?}");
            assert!(n.to_string().ends_with(", and 3 more"));
        }
        other => panic!("{other:?}"),
    }
}

#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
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
#[cfg(feature = "integration")]
#[test]
fn a_step_stopped_between_commit_and_push_pushes_once() {
    let e = env();
    e.write("a.txt", "one\n");
    let made = e
        .trees
        .work_step(&e.dir, &e.file, None, &rules(), Until::Commit)
        .now()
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
#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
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

#[cfg(feature = "integration")]
#[test]
fn status_reports_branch_heads_and_changed_files() {
    let e = env();
    let s = e.trees.work_status(&e.dir, &e.file).now().unwrap();
    assert_eq!(s.on.as_deref(), Some(e.branch()));
    assert_eq!((s.head, s.pushed, s.operation), (e.head(), Ok(None), None));
    assert!(s.changed.is_empty());
    e.write("a.txt", "one\n");
    let done = e.checkpoint("A").unwrap();
    e.write("b.txt", "two\n");
    let s = e.trees.work_status(&e.dir, &e.file).now().unwrap();
    assert_eq!(s.pushed, Ok(Some(done.head)));
    assert_eq!(s.changed.items, vec!["?? b.txt".to_string()]);
}

#[test]
fn added_lines_are_numbered_in_the_new_file() {
    // The second header carries the trailing tab git writes after a name with a space;
    // sections, not header names, identify the files.
    let diff = "diff --git a.txt a.txt\n--- a.txt\n+++ a.txt\n@@ -1 +1,2 @@\n-old\n+new\n+++x\n@@ -5,0 +7 @@\n+seven\ndiff --git two words two words\n--- two words\t\n+++ two words\t\n@@ -0,0 +1 @@\n+b1\n";
    let (added, sections) = added_lines(diff);
    assert_eq!(sections, 2);
    let got: Vec<_> = added
        .into_iter()
        .map(|(i, l, t)| format!("{i}:{l}:{t}"))
        .collect();
    assert_eq!(got, ["0:1:new", "0:2:++x", "0:7:seven", "1:1:b1"]);
}

#[cfg(feature = "integration")]
impl Env {
    fn flag(&self, name: &str, on: bool) {
        let p = self.root.join(name);
        if on {
            std::fs::write(p, "").unwrap();
        } else {
            std::fs::remove_file(p).unwrap();
        }
    }
    fn git_dir(&self) -> PathBuf {
        self.trees
            .git
            .checkout_git_dir(&self.src())
            .unwrap()
            .unwrap()
    }
}

/// Review 14993 P1: an owed commit is never replaced by one that lacks it.
#[cfg(feature = "integration")]
#[test]
fn an_owed_commit_is_never_replaced_by_one_lacking_it() {
    let e = env();
    e.flag("push-off", true);
    e.write("a.txt", "one\n");
    let owed = match e.turn_end().unwrap_err() {
        Refused::Push { local, remote, .. } => {
            assert_eq!(remote, None);
            local
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(e.record().pending.as_deref(), Some(owed.as_str()));
    e.git
        .run(&e.src(), ["reset", "--quiet", "--hard", &e.file.start])
        .unwrap();
    e.write("b.txt", "two\n");
    match e.checkpoint("Replacement").unwrap_err() {
        Refused::Blocked(why) => {
            assert!(
                why.contains(&owed) && why.contains("owed to origin"),
                "{why}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(e.head(), e.file.start, "nothing committed");
    assert_eq!(e.status(), "?? b.txt\n", "nothing staged");
    assert_eq!(e.record().pending.as_deref(), Some(owed.as_str()));
    // Brought back: the next commit holds the debt, and its push pays it.
    e.git
        .run(&e.src(), ["merge", "--quiet", "--ff-only", &owed])
        .unwrap();
    e.flag("push-off", false);
    let done = e.checkpoint("B").unwrap();
    assert!(done.pushed);
    assert_eq!(e.rev(&e.src(), "HEAD^"), owed);
    assert_eq!(e.record().pending, None);
    assert_eq!(e.pushes(), 1);
}

/// Review 14993 P1: the debt is written before origin is read.
#[cfg(feature = "integration")]
#[test]
fn an_unreachable_origin_leaves_the_new_commit_owed() {
    let e = env();
    e.flag("remote-off", true);
    e.write("a.txt", "one\n");
    assert!(
        e.trees
            .work_turn_end(&e.dir, &e.file, &rules())
            .now()
            .is_err()
    );
    let made = e.head();
    assert_ne!(made, e.file.start);
    let rec = e.record();
    assert_eq!(rec.pending.as_deref(), Some(made.as_str()));
    assert!(rec.held.unwrap().starts_with("commit or push failed"));
    e.flag("remote-off", false);
    let done = e.turn_end().unwrap();
    assert_eq!(
        (done.commit, done.head.as_str(), done.pushed),
        (None, made.as_str(), true)
    );
    assert_eq!(e.record().pending, None);
    assert_eq!(e.pushes(), 1);
}

/// Review 14993 P1: a rewind past a pushed commit is blocked before anything is staged.
#[cfg(feature = "integration")]
#[test]
fn a_rewind_past_a_pushed_commit_is_blocked_before_staging() {
    let e = env();
    e.write("a.txt", "one\n");
    let pushed = e.turn_end().unwrap().head;
    e.git
        .run(&e.src(), ["reset", "--quiet", "--hard", "HEAD^"])
        .unwrap();
    for dirty in [false, true] {
        if dirty {
            e.write("b.txt", "two\n");
        }
        match e.checkpoint("Again").unwrap_err() {
            Refused::Blocked(why) => {
                assert!(why.contains(&pushed) && why.contains("on origin"), "{why}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(e.head(), e.file.start);
        assert!(e.record().held.is_some(), "the refusal stays held");
    }
    assert_eq!(e.status(), "?? b.txt\n", "nothing staged");
    assert_eq!(e.pushes(), 1);
}

/// Review 14993 P2: the tree's own index is not changed by a refusal, and a copy left by a
/// step stopped after staging is not the index.
#[cfg(feature = "integration")]
#[test]
fn the_trees_own_index_is_untouched_by_a_refusal_or_a_stopped_step() {
    let e = env();
    let index = e.git_dir().join("index");
    let copy = e.git_dir().join("hgl-ai-work.index");
    std::fs::write(&copy, "left by a killed step").unwrap();
    e.write("ok.txt", "fine\n");
    e.write("x.orig", "left over\n");
    let before = std::fs::read(&index).unwrap();
    let status = e.status();
    assert!(matches!(
        e.checkpoint("Add").unwrap_err(),
        Refused::Hygiene(_)
    ));
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert_eq!(e.status(), status);
    assert!(!copy.exists());
    std::fs::remove_file(e.src().join("x.orig")).unwrap();
    let done = e.checkpoint("Add").unwrap();
    assert_eq!(done.commit.as_deref(), Some(e.head().as_str()));
    assert_eq!(e.status(), "", "the index matches the commit");
}

/// Review 14993 P2: markers of a path's own `conflict-marker-size`.
#[cfg(feature = "integration")]
#[test]
fn conflict_markers_of_a_configured_size_are_refused() {
    let e = env();
    let src = e.src();
    e.write(".gitattributes", "c.txt conflict-marker-size=10\n");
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
    let text = std::fs::read_to_string(src.join("c.txt")).unwrap();
    assert!(text.starts_with("<<<<<<<<<< "), "{text}");
    e.git.run(&src, ["add", "c.txt"]).unwrap();
    let pushed = e.pushes();
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => {
            assert_eq!(n.items, vec!["c.txt:1".to_string(), "c.txt:5".to_string()])
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(e.pushes(), pushed);
    assert!(is_marker("<<< x", 3) && is_marker(">>>>>>>", 7) && is_marker("||||||| base", 7));
    assert!(!is_marker("<<<<<<<< x", 7) && !is_marker("<<<<<<<x", 7) && !is_marker("<<", 3));
}

/// hgl-ai#4879: Git shows the first file as binary, and its text merge leaves markers in it.
/// The second has them in the checkout's encoding, and the third quotes the merged commit.
#[cfg(feature = "integration")]
#[test]
fn conflict_markers_that_a_plain_text_diff_does_not_show_are_refused() {
    let utf16 = |text: &str| text.chars().flat_map(|c| [c, '\0']).collect::<String>();
    for (attributes, encoded, quotes) in [
        ("c.txt -diff merge=text", false, false),
        ("c.txt working-tree-encoding=UTF-16LE", true, false),
        ("c.txt -diff merge=text", false, true),
    ] {
        let e = env();
        let write = |text: &str| match encoded {
            true => e.write("c.txt", &utf16(text)),
            false => e.write("c.txt", text),
        };
        commit(&e.git, &e.seed, "c.txt", "theirs\n", "main moved");
        let base = e.land(&[]);
        e.write(".gitattributes", &format!("{attributes}\n"));
        write(&if quotes {
            format!("> {base}\nours\n")
        } else {
            "ours\n".into()
        });
        e.turn_end().unwrap();
        let before = e.head();
        e.shown(&base);
        assert_eq!(e.record().merging.unwrap().sizes, Some([7].into()));
        let pushed = e.pushes();
        // The markers alone take more than the limit of `rules`.
        let mut rules = rules();
        rules.max_file_bytes = 1000;
        // Unmerged in the index, then marked as resolved.
        for add in [false, true] {
            if add {
                e.git.run(&e.src(), ["add", "c.txt"]).unwrap();
            }
            let end = e.trees.work_turn_end(&e.dir, &e.file, &rules);
            match end.now().unwrap().unwrap_err() {
                Refused::Conflict(n) => assert_eq!(n.items[0], "c.txt:1", "{n:?}"),
                other => panic!("{other:?}"),
            }
            assert_eq!((e.head(), e.pushes()), (before.clone(), pushed));
            // Another size for later merges changes nothing of the markers that are there.
            let wider = format!("{attributes} conflict-marker-size=10\n");
            e.write(".gitattributes", &wider);
        }
        write("both\n");
        assert!(e.turn_end().unwrap().pushed);
        assert_eq!(e.rev(&e.src(), "HEAD^2"), base);
    }
}

/// hgl-ai#4879: another Git does not take the work lock. It cannot move the branch in the
/// merge, and its files outlive a merge that it did move.
#[cfg(feature = "integration")]
#[test]
fn a_conflict_is_merged_only_onto_the_head_that_it_is_of() {
    let e = env();
    e.write("both.txt", "ours\n");
    e.write("tracked.txt", "one\n");
    e.turn_end().unwrap();
    commit(&e.git, &e.seed, "both.txt", "theirs\n", "main moved");
    commit(&e.git, &e.seed, "added.txt", "theirs\n", "main moved again");
    // A name that is free after the merge.
    let base = e.land(&["rm", "--quiet", "README"]);
    let head = e.head();
    let none = |_: &str| Some("late".to_owned());
    let merged = e.trees.merge_conflict(&e.dir, &base, &none).unwrap();
    assert_eq!(merged, Merged::Stale("late".into()));
    assert_eq!((e.record().merging, e.status()), (None, String::new()));

    // After the last check, right before the merge.
    let src = e.src();
    let edit = format!(
        "{}echo two >>'{src}/tracked.txt'\necho new >'{src}/new.txt'\n",
        e.user_git("commit --quiet --allow-empty -m moved"),
        src = src.display()
    );
    e.at("merge", &edit);
    let stale = |now: &str| (now != head).then(|| "late".to_owned());
    let merged = e.trees.merge_conflict(&e.dir, &base, &stale).unwrap();
    assert_eq!((merged, e.head()), (Merged::Yes, head.clone()));
    let kept = || {
        let text = |name: &str| std::fs::read_to_string(src.join(name)).unwrap();
        assert_eq!(text("tracked.txt"), "one\ntwo\n");
        assert_eq!(text("new.txt"), "new\n");
    };
    kept();

    // The role died there. The next one takes the merge away, and nothing else.
    let git = |args: &[&str]| e.git.run(&src, args).unwrap();
    let gone = || {
        let text = std::fs::read_to_string(src.join("both.txt")).unwrap();
        assert_eq!((text.as_str(), e.head()), ("ours\n", head.clone()));
        assert!(!src.join("added.txt").exists() && !e.git_dir().join("MERGE_HEAD").exists());
        assert!(src.join("README").is_file());
        assert_eq!(e.record().merging, None);
    };
    let clear = || {
        git(&["reset", "--quiet", "--hard"]);
        git(&["clean", "--quiet", "-fd"]);
    };
    e.trees.drop_merge(&e.dir).unwrap();
    gone();
    kept();
    clear();

    // Also when it died after labeling separators and before saving the work tree.
    e.at("merge", &edit);
    let merged = e.trees.merge_conflict(&e.dir, &base, &stale).unwrap();
    assert_eq!(merged, Merged::Yes);
    let mut rec = e.record();
    assert!(rec.merging.as_ref().unwrap().labeled.is_some());
    rec.merging.as_mut().unwrap().tree = None;
    write_work(&e.dir, &rec).unwrap();
    e.trees.drop_merge(&e.dir).unwrap();
    gone();
    kept();
    clear();

    // So does the undoing of a merge that had to be clean.
    e.at("merge", &edit);
    let merged = e.trees.merge_main(&e.dir, &base, MergeFor::Ready).unwrap();
    assert_eq!(merged, Merged::No("it conflicts in both.txt".into()));
    gone();
    kept();
    clear();

    // A change to a file of the merge itself keeps all of it.
    let merged = e.trees.merge_conflict(&e.dir, &base, &stale).unwrap();
    assert_eq!(merged, Merged::Yes);
    e.write("added.txt", "mine\n");
    let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
    assert!(why.ends_with("it was not undone: added.txt"), "{why}");
    assert!(e.record().merging.is_some() && e.git_dir().join("MERGE_HEAD").exists());
    // So does one that only the index has, and somebody's resolution of the conflict.
    git(&["add", "added.txt"]);
    e.write("added.txt", "theirs\n");
    let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
    assert!(why.ends_with("it was not undone: added.txt"), "{why}");
    assert_eq!(git(&["show", ":added.txt"]), "mine\n");
    git(&["add", "added.txt"]);
    let conflict = std::fs::read_to_string(src.join("both.txt")).unwrap();
    e.write("both.txt", "settled\n");
    let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
    assert!(why.ends_with("it was not undone: both.txt"), "{why}");
    let text = std::fs::read_to_string(src.join("both.txt")).unwrap();
    assert_eq!(text, "settled\n");
    e.write("both.txt", &conflict);
    // And another file under the name of one that has to come back.
    std::fs::create_dir(src.join("README")).unwrap();
    e.write("README/note", "mine\n");
    for staged in [false, true] {
        if staged {
            git(&["add", "README/note"]);
            std::fs::remove_dir_all(src.join("README")).unwrap();
        }
        let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(why.ends_with("it was not undone: README/note"), "{why}");
        assert!(e.record().merging.is_some() && src.join("added.txt").exists());
    }
    assert_eq!(git(&["show", ":README/note"]), "mine\n");
    git(&["rm", "--quiet", "--cached", "README/note"]);

    // A file that changes after the checks is given back as it is.
    let added = src.join("added.txt");
    let late = format!(
        "echo mine >'{}'\n{}",
        added.display(),
        e.tried("add added.txt", "late-edit")
    );
    e.at("update-index", &late);
    let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
    e.failed_on_a_lock("late-edit");
    assert!(why.ends_with("it was not undone: added.txt"), "{why}");
    assert_eq!(std::fs::read_to_string(&added).unwrap(), "mine\n");
    let text = std::fs::read_to_string(src.join("both.txt")).unwrap();
    assert_eq!(text, conflict);
    assert_eq!(e.record().merging.unwrap().restoring, None);
    e.write("added.txt", "theirs\n");

    // One that comes while the files are written stays, and the next step goes on, also
    // where a model was shown the merge.
    let both = src.join("both.txt");
    e.at(
        "checkout-index",
        &format!("echo mine >'{}'\n", both.display()),
    );
    let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
    assert!(why.contains("both.txt already exists"), "{why}");
    assert_eq!(std::fs::read_to_string(&both).unwrap(), "mine\n");
    assert!(added.exists());
    let undo = e.dir.join("undo");
    assert!(!undo.exists());
    assert!(!undo.join(aside::name_of(b"both.txt")).exists());
    assert!(!undo.join(aside::name_of(b"added.txt")).exists());
    let mut rec = e.record();
    let merging = rec.merging.as_mut().unwrap();
    assert!(merging.restoring.is_some());
    merging.shown = true;
    write_work(&e.dir, &rec).unwrap();
    let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
    assert!(why.ends_with("it was not undone: both.txt"), "{why}");
    e.write("both.txt", &conflict);

    // Whoever has a file open can write to it after it was moved, or make it anew.
    let write = format!(
        "for f in '{}'/*; do if [ \"$(cat \"$f\")\" = theirs ]; then echo mine >\"$f\"; fi; done\n",
        e.dir.join("undo").display()
    );
    let anew = format!("echo mine >'{}'\n", added.display());
    for script in [write, anew] {
        e.write("both.txt", &conflict);
        e.at("checkout-index", &script);
        let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(why.ends_with("not wholly undone: added.txt"), "{why}");
        let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(why.ends_with("it was not undone: added.txt"), "{why}");
        assert_eq!(std::fs::read_to_string(&added).unwrap(), "mine\n");
        assert!(e.record().merging.is_some() && e.git_dir().join("MERGE_HEAD").exists());
        e.write("added.txt", "theirs\n");
    }

    // Nobody stages anything between the checks and the new index.
    let late = format!(
        "echo mine >'{added}'\n{}echo theirs >'{added}'\n",
        e.tried("add added.txt", "late-add"),
        added = added.display()
    );
    e.at("update-index", &late);
    e.trees.drop_merge(&e.dir).unwrap();
    e.failed_on_a_lock("late-add");
    gone();
    assert_eq!(e.status(), "");
    assert!(!e.git_dir().join("index.lock").exists());
    assert!(!e.dir.join("undo").exists());

    // A run was given the merge, and the role died after only an unrelated edit.
    e.at("merge", &edit);
    e.shown(&base);
    e.write("own.txt", "own\n");
    e.trees.drop_merge(&e.dir).unwrap();
    gone();
    kept();
    assert_eq!(
        std::fs::read_to_string(src.join("own.txt")).unwrap(),
        "own\n"
    );
    clear();

    // Settling a merge path back to HEAD's version still keeps a shown merge.
    e.shown(&base);
    e.write("both.txt", "ours\n");
    e.trees.drop_merge(&e.dir).unwrap();
    assert!(e.record().merging.is_some() && e.git_dir().join("MERGE_HEAD").exists());
    assert_eq!(
        std::fs::read_to_string(src.join("both.txt")).unwrap(),
        "ours\n"
    );
    clear();
    e.trees.drop_merge(&e.dir).unwrap();
    let mut rec = e.record();
    rec.merging = None;
    write_work(&e.dir, &rec).unwrap();

    // The branch moved before the next role.
    e.at("merge", &edit);
    let merged = e.trees.merge_conflict(&e.dir, &base, &stale).unwrap();
    assert_eq!(merged, Merged::Yes);
    let moved = git(&["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "moved"]);
    git(&["update-ref", "HEAD", moved.trim()]);
    let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
    assert!(why.contains("the branch moved from"), "{why}");
    kept();
    assert!(e.record().merging.is_some() && e.git_dir().join("MERGE_HEAD").exists());

    // Nothing of it is left once somebody cleared it away.
    clear();
    e.trees.drop_merge(&e.dir).unwrap();
    assert_eq!((e.record().merging, e.head()), (None, moved.trim().into()));
}

/// hgl-ai#4997: the merge's own labels tell its markers, whatever their size.
#[test]
fn the_markers_of_a_merge_are_known_by_their_labels_and_the_sizes_it_used() {
    let (main, base) = ("a1".repeat(20), "b2".repeat(20));
    let short = &base[..7];
    for n in [1, 3, 7, 8, 10] {
        let mut labels = Labels {
            heads: vec![main.clone()],
            bases: vec![base.clone()],
            sizes: Some([n].into()),
        };
        let line = |c: &str, label: &str| format!("{} {label}", c.repeat(n));
        let mark = |c: &str, label: &str| labels.mark(&line(c, label));
        assert!(mark("<", "HEAD") && mark("<", "HEAD:old name") && mark("<", "HEAD\r"));
        assert!(mark(">", &main) && mark(">", &format!("{main}:new")));
        assert!(mark("=", &main) && mark("=", &format!("{main}\r")));
        assert!(!mark("=", "HEAD") && !mark("=", "") && !labels.mark(&"=".repeat(n)));
        assert!(mark("|", short) && mark("|", &format!("{short}:old")));
        assert!(mark("|", "merged common ancestors") && mark("|", "empty tree"));
        assert!(!mark("<", "HEADER") && !mark(">", "HEAD") && !mark(">", &base));
        assert!(!mark("|", "cell") && !mark("|", &main[..7]) && !mark("|", ""));
        assert!(!labels.mark("") && !labels.mark("HEAD") && !labels.mark("<<<HEAD"));
        // Text of another size is a quote, or a shell's redirection.
        assert!(!labels.mark(&format!("{} {main}", ">".repeat(n + 1))));
        assert!(!labels.mark(&format!("{} HEAD", "<".repeat(n + 1))));
        // Where the sizes are not known, the label tells.
        labels.sizes = None;
        assert!(labels.mark(&line("<", "HEAD")));
        labels.sizes = Some(Default::default());
        assert!(
            !labels.mark(&line("<", "HEAD")),
            "a merge without a conflict"
        );
    }
}

/// hgl-ai#4997: a merged file can be more than the memory holds, and a marker of any length.
#[test]
fn the_sizes_of_a_merge_are_those_of_its_whole_conflicts() {
    use std::collections::BTreeSet;
    let main = "a1".repeat(20);
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![],
        sizes: None,
    };
    let sizes = |text: &[u8]| labels.written(text).unwrap();
    let open = |n: usize| format!("{} HEAD", "<".repeat(n));
    let end = |n: usize| format!("{} {main}", ">".repeat(n));
    for n in [1, 7, 4096, 10_000] {
        // A quote of the merged commit closes nothing, and the last line needs no end.
        let quoted = format!("> {main}\n{}\r\nx\n{}", open(n), end(n));
        assert_eq!(sizes(quoted.as_bytes()), BTreeSet::from([n]));
    }
    let path = "name ".repeat(1000);
    let two = [
        open(7),
        end(7),
        format!("{}:{path}", open(8)),
        format!("{}:{path}", end(8)),
    ];
    assert_eq!(sizes(two.join("\n").as_bytes()), BTreeSet::from([7, 8]));
    for none in [
        String::new(),
        format!("{}\n{}\n", open(7), end(8)),
        format!("{}\nx{}\n", open(7), end(7)),
        format!("{}\n>x{}\n", open(7), end(7)),
        format!("{}\n>>>>>>> side\n", open(7)),
        format!("{}\n>>>>>>>{main}\n", open(7)),
    ] {
        assert!(sizes(none.as_bytes()).is_empty(), "{none}");
    }
}

/// hgl-ai#5056: which `===` line is Git's, where a side's text has one of the same length.
#[test]
fn the_separator_of_a_conflict_is_labeled_and_a_side_s_own_line_is_not() {
    let (main, base) = ("a1".repeat(20), "b2".repeat(20));
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![base.clone()],
        sizes: None,
    };
    let conflict = |n: usize, [ours, common, theirs]: [&str; 3], separator: &str| {
        let line = |c: &str| c.repeat(n);
        format!(
            "{} HEAD\n{ours}{} {}\n{common}{separator}\n{theirs}{} {main}\n",
            line("<"),
            line("|"),
            &base[..7],
            line(">"),
        )
    };
    let title = |t: &str| format!("{t}\n=======\n");
    let (ours, old, new) = (title("Ours"), title("Old"), title("New"));
    let quote = format!("<<<<<<< HEAD\n{new}");
    let (ours, old, new, quote) = (&ours[..], &old[..], &new[..], &quote[..]);
    let many: String = (0..100).map(|n| title(&format!("Title {n}"))).collect();
    let many = &many[..];
    for (n, sides) in [
        (7, ["o\n", "b\n", "t\n"]),
        (1, ["o\n", "b\n", "t\n"]),
        (4096, ["o\n", "b\n", "t\n"]),
        (7, [ours, "", ""]),
        (7, [ours, old, "t\n"]),
        (7, [ours, "b\n", new]),
        (7, [ours, old, new]),
        (7, ["o\n", "", new]),
        (7, ["o\n", "b\n", quote]),
        (7, ["o\n", "b\n", many]),
    ] {
        let bare = "=".repeat(n);
        let label = format!("{bare} {main}");
        let around = |separator: &str| {
            let conflict = conflict(n, sides, separator);
            format!("Top\n{bare}\n{conflict}End\n{bare}\n{conflict}")
        };
        let known = Some((sides[1].as_bytes(), sides[2].as_bytes()));
        let labeled = |text: &str| {
            let out = labels.separated(text.as_bytes(), &[n].into(), &main, known);
            out.map(|text| String::from_utf8(text).unwrap())
        };
        assert_eq!(labeled(&around(&bare)), Some(around(&label)), "{sides:?}");
        let crlf = |text: String| text.replace('\n', "\r\n");
        assert_eq!(labeled(&crlf(around(&bare))), Some(crlf(around(&label))));
        assert_eq!(labeled(&title("Top")), None);
    }

    // Where the sides are not known or do not tell, no line that can be Git's is left out.
    let text = conflict(7, ["o\n", old, new], "=======");
    for unknown in [None, Some((&b"x\n"[..], &b"y\n"[..]))] {
        let out = labels.separated(text.as_bytes(), &[7].into(), &main, unknown);
        let out = String::from_utf8(out.unwrap()).unwrap();
        assert_eq!(out.matches(&format!("======= {main}\n")).count(), 3);
    }
}

/// hgl-ai#5056: repeated lines are not compared again from each place where they begin. In
/// pairs, this would be 10 billion lines.
#[test]
fn the_separator_is_found_in_a_long_text_of_one_line() {
    let same = |n: usize| vec![&b"x"[..]; n];
    let separator = &b"======="[..];
    let mut part = same(100_000);
    part.extend([&b"Title"[..], separator]);
    let mut theirs = same(200_000);
    theirs.extend(&part);
    let mut common = same(200_000);
    common.push(b"base");
    let mut lines = vec![&b"base"[..], separator];
    lines.extend(&part);
    assert_eq!(separators_of(&lines, 7, Some(&(common, theirs))), [1]);

    let text =
        |t: &'static str| -> Vec<&'static [u8]> { t.split(' ').map(str::as_bytes).collect() };
    for (part, of, wanted) in [
        ("a b", "a a b", 2),
        ("a a b", "a a a b", 3),
        ("a b a b c", "a b a b a b c", 5),
        ("a b c", "b c a b", 2),
        ("a b", "b c", 0),
    ] {
        assert_eq!(
            longest_start(&text(part), &text(of)),
            wanted,
            "{part}: {of}"
        );
    }
    assert_eq!(
        (longest_start(&[], &same(1)), longest_start(&same(1), &[])),
        (0, 0)
    );
}

/// hgl-ai#5056: a quoted marker names no path outside a conflict, and none that no command
/// can take.
#[test]
fn the_paths_of_the_sides_are_those_that_a_conflict_names() {
    let main = "a1".repeat(20);
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![],
        sizes: None,
    };
    let paths = |text: &str| {
        let (common, theirs) = labels.paths(text.as_bytes(), &[7].into());
        let text = |p: &[u8]| String::from_utf8(p.to_vec()).unwrap();
        (
            common.into_iter().map(text).collect::<Vec<_>>(),
            theirs.map(text),
        )
    };
    let base = "||||||| empty tree";
    let conflict = |common: &str, theirs: &str| {
        format!("<<<<<<< HEAD:o\n{base}{common}\n=======\n>>>>>>> {main}{theirs}\n")
    };
    let quoted = format!("{base}:../quote\n>>>>>>> {main}:quote\n");
    let real = conflict(":b: c", ":t");
    let wanted = (vec!["b: c".to_string()], Some("t".to_string()));
    assert_eq!(paths(&format!("{quoted}{real}{quoted}")), wanted);
    for none in [
        "".to_string(),
        ":a\0b".into(),
        format!(":{}", "x".repeat(4097)),
    ] {
        assert_eq!(paths(&conflict(&none, &none)), (vec![], None));
    }
}

/// hgl-ai#5056: a conflict in the merged text of another one, each with its own size.
#[test]
fn a_conflict_in_another_one_leaves_no_separator_without_a_label() {
    let main = "a1".repeat(20);
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![],
        sizes: None,
    };
    let conflict = |n: usize, ours: &str, label: &str| {
        let line = |c: &str| c.repeat(n);
        format!(
            "{} HEAD\n{ours}{} empty tree\n{}{label}\nt\n{} {main}\n",
            line("<"),
            line("|"),
            line("="),
            line(">"),
        )
    };
    let both = |label: &str| conflict(7, &conflict(8, "o\n", label), label);
    let out = labels.separated(both("").as_bytes(), &[7, 8].into(), &main, None);
    let out = String::from_utf8(out.unwrap()).unwrap();
    assert_eq!(out, both(&format!(" {main}")));
}

/// hgl-ai#5056: a separator without a label would be committed, so there is no such merge.
#[cfg(feature = "integration")]
#[test]
fn a_merge_with_a_conflict_in_a_file_too_large_to_label_is_not_kept() {
    let e = env();
    let text = |side: &str| format!("{}\n1\n2\n3\n{side}\n", "x".repeat(MAX_LABELED as usize));
    commit(&e.git, &e.src(), "c.txt", &text("ours"), "ours");
    commit(&e.git, &e.seed, "c.txt", &text("theirs"), "theirs");
    let base = e.land(&[]);
    let before = (e.head(), e.status());
    let merged = e.trees.merge_main(&e.dir, &base, MergeFor::SentBack);
    let Merged::No(why) = merged.unwrap() else {
        panic!("the merge was kept");
    };
    assert!(
        why.contains("the conflict in c.txt") && why.contains("too large"),
        "{why}"
    );
    assert_eq!((e.head(), e.status()), before);
    assert_eq!(e.record().merging, None);
    assert!(!e.git_dir().join("MERGE_HEAD").exists());
}

/// hgl-ai#4997: the journal has the sizes of the markers, and none for a merge without any.
#[cfg(feature = "integration")]
#[test]
fn a_merge_journals_the_sizes_of_its_markers() {
    use std::collections::BTreeSet;
    let sizes = |e: &Env| e.record().merging.unwrap().sizes;
    let e = env();
    commit(&e.git, &e.seed, "more.txt", "more\n", "main moved");
    e.shown(&e.land(&[]));
    assert_eq!(sizes(&e), Some(Default::default()));

    for (attributes, wanted) in [
        ("", Some(BTreeSet::from([7]))),
        (
            "c.txt conflict-marker-size=10\n",
            Some(BTreeSet::from([10])),
        ),
        // Git takes one side whole and writes no marker.
        (
            "c.txt -merge conflict-marker-size=1\n",
            Some(BTreeSet::new()),
        ),
        // The work tree has the markers in another form.
        (
            "c.txt filter=signs conflict-marker-size=10\n",
            Some(BTreeSet::from([10])),
        ),
    ] {
        let e = env();
        for (name, tr) in [("smudge", "tr '<>' '()'"), ("clean", "tr '()' '<>'")] {
            let name = format!("filter.signs.{name}");
            e.git.run(&e.src(), ["config", &name, tr]).unwrap();
        }
        commit(&e.git, &e.src(), ".gitattributes", attributes, "attributes");
        commit(&e.git, &e.src(), "c.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "c.txt", "theirs\n", "theirs");
        e.shown(&e.land(&[]));
        assert_eq!(sizes(&e), wanted, "{attributes}");
    }
}

/// hgl-ai#4997: more than a pipe holds, before the text itself.
#[cfg(feature = "integration")]
#[test]
fn a_merged_file_is_read_beside_all_that_git_says() {
    let e = env();
    commit(&e.git, &e.src(), "c.txt", "ours\n", "ours");
    commit(&e.git, &e.seed, "c.txt", "theirs\n", "theirs");
    let base = e.land(&[]);
    e.at("blob", "head -c 300000 /dev/zero | tr '\\0' x >&2\n");
    e.shown(&base);
    assert!(e.root.join("at-blob.run").exists());
    assert_eq!(e.record().merging.unwrap().sizes, Some([7].into()));
}

#[test]
fn a_file_that_git_cannot_read_is_an_error_and_not_an_empty_one() {
    let f = crate::scripted::fixture();
    let read = || {
        let blob = args(&["cat-file", "blob", "x"]);
        f.trees.git.read(&f.dir.join("src"), &blob, |text| {
            let mut all = String::new();
            text.read_to_string(&mut all).map(|_| all)
        })
    };
    f.script.expect(&[("cat-file blob x", 0, "text")]);
    assert_eq!(read().unwrap(), "text");
    f.script.expect(&[("cat-file blob x", 128, "")]);
    let why = read().unwrap_err();
    assert!(
        matches!(
            why,
            TreeError::Git {
                code: Some(128),
                ..
            }
        ),
        "{why}"
    );
    f.script.done();
}
/// Review 14993 P2: no hook runs in a step, the fetch of origin's head included.
#[cfg(feature = "integration")]
#[test]
fn no_hook_runs_in_a_step() {
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    let clone = e.root.join("work/task/src/.git");
    let hooks = e.root.join("hooks");
    let ran = e.root.join("hook-ran");
    std::fs::create_dir_all(&hooks).unwrap();
    for hook in [
        "reference-transaction",
        "post-commit",
        "pre-push",
        "pre-commit",
    ] {
        let p = hooks.join(hook);
        let body = format!("#!/bin/sh\necho {hook} >> \"{}\"\n", ran.display());
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hooks_path = hooks.display().to_string();
    e.git
        .run(&clone, ["config", "core.hooksPath", &hooks_path])
        .unwrap();
    e.write("a.txt", "one\n");
    e.turn_end().unwrap();
    e.write("b.txt", "two\n");
    e.checkpoint("B").unwrap();
    e.trees.work_status(&e.dir, &e.file).now().unwrap();
    assert!(
        !ran.exists(),
        "{}",
        std::fs::read_to_string(&ran).unwrap_or_default()
    );
    // The hooks do run for git without the step's settings.
    e.git
        .run(&clone, ["update-ref", "refs/x", "refs/remotes/origin/main"])
        .unwrap();
    assert!(ran.exists());
}

#[cfg(feature = "integration")]
impl Env {
    /// A step stopped at `until`, as a bridge killed there would be.
    ///
    /// The step stops only while committing a change, so the caller must leave one it
    /// cannot miss: a change of the same size as the index's entry for the path, made
    /// in the entry's timestamp tick, matches the entry's stat and `git add` skips it
    /// without a content check (the racy-clean window, hgl-ai#864; the staging copy's
    /// preserved timestamp keeps the check in force, hgl-ai#907). The step then finishes
    /// instead of stopping, as `a_merge_cannot_start_while_a_recovery_holds_the_index` did
    /// on a Linux builder. Write a different-size change.
    fn stopped_at(&self, until: Until) {
        assert!(
            self.trees
                .work_step(&self.dir, &self.file, None, &rules(), until)
                .now()
                .is_err()
        );
    }
    /// Run `script` once at the next step's `diff --cached --quiet`.
    fn on_diff(&self, script: &str) {
        std::fs::write(self.root.join("on-diff"), script).unwrap();
    }
    /// A shell line that moves the tree's branch to `to`, as another process would.
    fn move_branch(&self, to: &str) -> String {
        format!(
            "env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{}' update-ref refs/heads/{} {to}\n",
            self.src().display(),
            self.file.local().unwrap()
        )
    }
}

/// Review 15402 P1: killed after the branch moved and before the debt was written, then
/// rewound: the commit is still owed, and the rewind is refused.
#[cfg(feature = "integration")]
#[test]
fn a_commit_killed_before_its_record_stays_owed_after_a_rewind() {
    let e = env();
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    assert_ne!(made, e.file.start);
    assert_eq!(
        e.record().pending,
        None,
        "killed before the debt was written"
    );
    // Review 15638 P1: rewound with the commit's changes gone and no reflog to read.
    e.git
        .run(&e.src(), ["reflog", "expire", "--expire=now", "--all"])
        .unwrap();
    e.git
        .run(&e.src(), ["reset", "--quiet", "--hard", &e.file.start])
        .unwrap();
    std::fs::remove_file(e.src().join("a.txt")).unwrap();
    e.write("b.txt", "two\n");
    match e.checkpoint("Replacement").unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains(&made) && why.contains("owed"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.head(), e.file.start);
    assert_eq!(e.status(), "?? b.txt\n", "nothing staged or committed");
    let rec = e.record();
    assert_eq!(
        (rec.pending.as_deref(), rec.committing),
        (Some(made.as_str()), None)
    );
    assert_eq!(e.pushes(), 0);
}

/// Review 15402 P2: killed after the branch moved and before the index was replaced: the
/// retry, with nothing new, finishes the index and pushes the commit once.
#[cfg(feature = "integration")]
#[test]
fn a_commit_killed_before_its_index_is_finished_by_the_retry() {
    let e = env();
    e.write("a.txt", "one\n");
    e.git.run(&e.src(), ["add", "a.txt"]).unwrap();
    e.write("a.txt", "one, then more\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    assert_ne!(e.status(), "", "the index is still the old one");
    let done = e.turn_end().unwrap();
    assert_eq!(
        (done.commit, done.head.as_str(), done.pushed),
        (None, made.as_str(), true)
    );
    assert_eq!(e.status(), "", "the index is the commit's");
    assert_eq!(e.origin().as_deref(), Some(made.as_str()));
    assert_eq!(e.record().committing, None);
    assert_eq!(e.pushes(), 1);
}

/// Killed after the journal and before the branch moved: never applied, so the retry
/// commits the same changes and pushes once.
#[cfg(feature = "integration")]
#[test]
fn a_commit_killed_before_the_branch_moved_is_made_again() {
    let e = env();
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Journal);
    assert_eq!(e.head(), e.file.start);
    assert!(e.record().committing.is_some());
    let journaled = e.record().committing.unwrap().commit;
    let done = e.turn_end().unwrap();
    // The exact journaled commit is applied, not a replacement.
    assert_eq!(
        (done.commit, done.head.as_str(), done.pushed),
        (None, journaled.as_str(), true)
    );
    assert_eq!(e.origin().as_deref(), Some(journaled.as_str()));
    assert_eq!(e.status(), "");
    assert_eq!(e.record().committing, None);
    assert_eq!(e.pushes(), 1);
}

/// A pin's commit is made from its parent alone, so a retry applies it whatever the
/// submodule's directory holds (hgl-ai#3100).
#[cfg(feature = "integration")]
#[test]
fn a_pin_s_commit_killed_before_the_branch_moved_is_applied() {
    let e = env();
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    let link = format!("160000,{old},dep");
    let src = e.src();
    e.git
        .run(&src, ["update-index", "--add", "--cacheinfo", &link])
        .unwrap();
    e.git.run(&src, ["commit", "-qm", "dep"]).unwrap();
    let start = e.head();
    let model = String::new();
    e.trees
        .work_begin(&e.dir, Stamp { model, ..stamp() })
        .unwrap();
    let pin = serde_json::json!({"want":[{"path":"dep","sha":new,"source":"dep main"}]});
    let pin = crate::pin::Pin::parse(&pin).unwrap();
    // The directory is missing.
    let pins = e.trees.pins_to_set(&[pin]).unwrap();
    let killed = e
        .trees
        .tracked_step(
            &e.dir,
            &e.file,
            (None, &pins),
            &rules(),
            Until::Journal,
            &mut None,
        )
        .now();
    assert!(killed.is_err());
    assert_eq!(e.head(), start);
    let journaled = e.record().committing.unwrap().commit;
    let done = e.turn_end().unwrap();
    assert_eq!(
        (done.commit, done.head.as_str(), done.pushed),
        (None, journaled.as_str(), true)
    );
    assert_eq!(e.rev(&src, "HEAD:dep"), new);
    assert_eq!(e.record().committing, None);
}

/// Review 15638 P1: rewound to the parent with the commit's changes still in the tree (and
/// no reflog): the exact commit is applied again and reaches origin, the new work on it.
#[cfg(feature = "integration")]
#[test]
fn a_rewind_keeping_the_commits_changes_applies_the_exact_commit() {
    let e = env();
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    e.git
        .run(&e.src(), ["reflog", "expire", "--expire=now", "--all"])
        .unwrap();
    e.git
        .run(&e.src(), ["reset", "--quiet", "--soft", &e.file.start])
        .unwrap();
    e.write("b.txt", "two\n");
    let done = e.checkpoint("B").unwrap();
    assert!(done.pushed);
    assert_eq!(e.rev(&e.src(), "HEAD^"), made);
    assert_eq!(e.origin().as_deref(), Some(done.head.as_str()));
    assert_eq!(e.status(), "");
    assert_eq!(e.pushes(), 1);
}

/// Review 15638 P1: stopped after the index was replaced and before the debt was written,
/// then a merge of the user's own conflicts: the retry leaves that merge and its unmerged
/// index, refuses, and owes the commit; no markers are committed or pushed.
#[cfg(feature = "integration")]
#[test]
fn a_users_merge_after_a_stopped_step_is_left_alone() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
    e.write("c.txt", "side\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "side"])
        .unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    // Not the checked-out content's size (hgl-ai#864): a change of the same size as the
    // index's entry, made in the entry's timestamp tick, is invisible to `git add`'s
    // stat check, and the step would then stop nowhere for the fixture to catch.
    e.write("c.txt", "ours, not base\n");
    e.stopped_at(Until::Installed);
    let made = e.head();
    assert_eq!(e.status(), "", "the index was installed");
    assert!(!e.git.output(&src, ["merge", "side"]).unwrap().ok);
    let side = e.rev(&src, "side");
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => assert_eq!(n.items, ["c.txt"]),
        other => panic!("{other:?}"),
    }
    let merge_head = std::fs::read_to_string(e.git_dir().join("MERGE_HEAD")).unwrap();
    assert_eq!(
        merge_head.trim(),
        side,
        "the user's merge is still in progress"
    );
    let unmerged = e
        .git
        .run(&src, ["diff", "--name-only", "--diff-filter=U"])
        .unwrap();
    assert_eq!(unmerged, "c.txt\n", "its unmerged index is kept");
    assert_eq!(e.head(), made);
    let rec = e.record();
    assert_eq!(
        (rec.pending.as_deref(), rec.committing),
        (Some(made.as_str()), None)
    );
    assert_eq!(e.pushes(), 1, "only the base was pushed");
}

/// Review 15638 P2: a tracked file turned into a symlink (two patch sections, one path).
#[cfg(feature = "integration")]
#[test]
fn a_file_turned_into_a_symlink_is_committed() {
    let e = env();
    e.write("a.txt", "one\n");
    e.checkpoint("A").unwrap();
    std::fs::remove_file(e.src().join("a.txt")).unwrap();
    std::os::unix::fs::symlink("README", e.src().join("a.txt")).unwrap();
    let done = e.checkpoint("Link").unwrap();
    assert!(done.commit.is_some() && done.pushed);
    let tree = e.git.run(&e.src(), ["ls-tree", "HEAD", "a.txt"]).unwrap();
    assert!(tree.starts_with("120000 "), "{tree}");
    assert_eq!(e.status(), "");
}

/// Review 15402 P1: a HEAD moved by another process mid-step neither replaces the debt nor
/// is pushed: the step pushes the exact head it checked, or commits nothing.
#[cfg(feature = "integration")]
#[test]
fn a_head_moved_mid_step_is_never_the_one_recorded_or_pushed() {
    let e = env();
    e.flag("push-off", true);
    e.write("a.txt", "one\n");
    let owed = match e.turn_end().unwrap_err() {
        Refused::Push { local, .. } => local,
        other => panic!("{other:?}"),
    };
    e.flag("push-off", false);
    // Clean retry: the branch is reset to the parent after the step read HEAD.
    e.on_diff(&e.move_branch(&e.file.start));
    let done = e.turn_end().unwrap();
    assert_eq!((done.commit, done.head.as_str()), (None, owed.as_str()));
    assert_eq!(e.origin().as_deref(), Some(owed.as_str()));
    assert_eq!(e.record().pending, None);
    // With changes: the branch moved in the compare-and-set's window refuses it.
    e.git
        .run(&e.src(), ["reset", "--quiet", "--hard", &owed])
        .unwrap();
    e.write("b.txt", "two\n");
    e.at("--create-reflog", &e.move_branch(&e.file.start));
    match e.checkpoint("B").unwrap_err() {
        Refused::Blocked(why) => assert!(why.starts_with("HEAD moved"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.head(), e.file.start, "only the other process moved it");
    let rec = e.record();
    assert_eq!(
        (rec.committing, rec.pushed.as_deref()),
        (None, Some(owed.as_str()))
    );
    assert_eq!(e.pushes(), 1);
}

/// Review 15402 P2: a staging-index lock left by a killed `git add` is recovered; one a
/// running process holds is not taken.
#[cfg(feature = "integration")]
#[test]
fn a_stale_staging_index_lock_is_recovered() {
    // Review 15895 P2: private index files and locks a stopped step left, even one still
    // open, neither block a later step nor are reused: each step names its own afresh.
    let e = env();
    let stale = [
        "hgl-ai-work.index.lock",
        "hgl-ai-work.read.index.lock",
        "hgl-ai-work.read.index",
    ];
    for name in stale {
        std::fs::write(e.git_dir().join(name), "left by a killed step").unwrap();
    }
    let held = std::fs::File::open(e.git_dir().join(stale[0])).unwrap();
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Ref);
    std::fs::write(e.git_dir().join(stale[1]), "left by a killed read-tree").unwrap();
    let done = e.turn_end().unwrap();
    assert!(done.pushed);
    assert_eq!(e.status(), "", "the recovery installed the commit's index");
    drop(held);
    for name in stale {
        assert!(!e.git_dir().join(name).exists(), "{name} removed");
    }
}

/// Review 15402 P2: the marker size of a path with a space (its patch header ends in a tab).
#[cfg(feature = "integration")]
#[test]
fn marker_sizes_follow_the_exact_path() {
    let e = env();
    let src = e.src();
    e.write(".gitattributes", "two?words.txt conflict-marker-size=10\n");
    e.write("two words.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", "-b", "side"])
        .unwrap();
    e.write("two words.txt", "side\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "side"])
        .unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    e.write("two words.txt", "ours\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "ours"])
        .unwrap();
    assert!(!e.git.output(&src, ["merge", "side"]).unwrap().ok);
    let text = std::fs::read_to_string(src.join("two words.txt")).unwrap();
    assert!(text.starts_with("<<<<<<<<<< "), "{text}");
    e.git.run(&src, ["add", "two words.txt"]).unwrap();
    let pushed = e.pushes();
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => assert_eq!(n.items, ["two words.txt:1", "two words.txt:5"]),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.pushes(), pushed);
}

/// Review 15402 P2: no step invokes a configured file monitor.
#[cfg(feature = "integration")]
#[test]
fn no_file_monitor_runs_in_a_step() {
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    let clone = e.root.join("work/task/src/.git");
    let ran = e.root.join("fsmonitor-ran");
    let hook = e.root.join("fsmonitor-hook");
    let body = format!("#!/bin/sh\necho ran >> \"{}\"\nexit 1\n", ran.display());
    std::fs::write(&hook, body).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hook_path = hook.display().to_string();
    e.git
        .run(&clone, ["config", "core.fsmonitor", &hook_path])
        .unwrap();
    e.write("a.txt", "one\n");
    e.turn_end().unwrap();
    e.write("b.txt", "two\n");
    e.checkpoint("B").unwrap();
    e.trees.work_status(&e.dir, &e.file).now().unwrap();
    assert!(!ran.exists(), "the file monitor ran in a step");
    // It does run for git without the step's settings.
    let _ = e.git.output(&e.src(), ["diff", "--cached", "--quiet"]);
    let _ = e.git.output(&e.src(), ["status", "--porcelain"]);
    assert!(ran.exists());
}

#[cfg(feature = "integration")]
impl Env {
    fn owed_ref(&self) -> Option<String> {
        let r = format!("{OWED_REF}/{}", self.file.local().unwrap());
        self.git
            .output(&self.src(), ["rev-parse", "--verify", "--quiet", &r])
            .unwrap()
            .ok
            .then(|| self.rev(&self.src(), &r))
    }
}

/// Review 15787 P1: an ancestry lookup that fails during recovery keeps the journal and
/// the debt, and the journaled commit stays reachable; the next step pushes it.
#[cfg(feature = "integration")]
#[test]
fn a_failed_ancestry_lookup_keeps_the_journal_and_the_debt() {
    let e = env();
    e.flag("push-off", true);
    e.write("a.txt", "one\n");
    let owed = match e.turn_end().unwrap_err() {
        Refused::Push { local, .. } => local,
        other => panic!("{other:?}"),
    };
    assert_eq!(e.owed_ref().as_deref(), Some(owed.as_str()));
    e.write("b.txt", "two\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    e.flag("ancestry-off", true);
    assert!(
        e.trees
            .work_turn_end(&e.dir, &e.file, &rules())
            .now()
            .is_err()
    );
    let rec = e.record();
    assert_eq!(rec.committing.map(|j| j.commit), Some(made.clone()));
    assert_eq!(rec.pending.as_deref(), Some(owed.as_str()));
    assert_eq!(e.owed_ref().as_deref(), Some(made.as_str()));
    assert_eq!(e.pushes(), 0);
    e.flag("push-off", false);
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
    assert_eq!(e.origin().as_deref(), Some(made.as_str()));
    let rec = e.record();
    assert_eq!((rec.committing, rec.pending), (None, None));
    assert_eq!(e.owed_ref(), None, "paid: the ref goes");
}

/// Review 15787 P1: a rewound journaled commit survives `gc --prune=now` while owed.
#[cfg(feature = "integration")]
#[test]
fn an_owed_commit_stays_reachable_after_a_rewind() {
    let e = env();
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    e.git
        .run(&e.src(), ["reset", "--quiet", "--hard", &e.file.start])
        .unwrap();
    std::fs::remove_file(e.src().join("a.txt")).unwrap();
    e.git
        .run(&e.src(), ["reflog", "expire", "--expire=now", "--all"])
        .unwrap();
    e.git
        .run(&e.src(), ["gc", "--quiet", "--prune=now"])
        .unwrap();
    assert!(matches!(e.turn_end().unwrap_err(), Refused::Blocked(_)));
    assert!(
        e.git
            .output(&e.src(), ["cat-file", "-e", &format!("{made}^{{commit}}")])
            .unwrap()
            .ok
    );
    assert_eq!(e.owed_ref().as_deref(), Some(made.as_str()));
}

/// Review 15787 P1: the same side merged again, unresolved, after a stopped merge commit:
/// recovery neither moves HEAD nor quits that merge nor touches its index.
#[cfg(feature = "integration")]
#[test]
fn a_repeated_merge_of_the_same_side_is_left_alone() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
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
    let parent = e.head();
    assert!(!e.git.output(&src, ["merge", "side"]).unwrap().ok);
    e.write("c.txt", "both\n");
    e.git.run(&src, ["add", "c.txt"]).unwrap();
    e.stopped_at(Until::Ref);
    let made = e.head();
    assert_eq!(e.rev(&src, &format!("{made}^2")), e.rev(&src, "side"));
    // The user undoes it and merges the same side again, resolving in the file only.
    e.git
        .run(&src, ["reset", "--quiet", "--hard", &parent])
        .unwrap();
    assert!(!e.git.output(&src, ["merge", "side"]).unwrap().ok);
    e.write("c.txt", "both\n");
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => assert_eq!(n.items, ["c.txt"]),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.head(), parent, "HEAD not moved");
    let merge_head = std::fs::read_to_string(e.git_dir().join("MERGE_HEAD")).unwrap();
    assert_eq!(merge_head.trim(), e.rev(&src, "side"), "the merge is kept");
    let unmerged = e
        .git
        .run(&src, ["diff", "--name-only", "--diff-filter=U"])
        .unwrap();
    assert_eq!(unmerged, "c.txt\n", "its unmerged index is kept");
    assert_eq!(e.record().pending.as_deref(), Some(made.as_str()));
}

/// Review 15787 P1: the index is replaced only under git's own `index.lock`, in both
/// installation paths; staging that holds the lock is never overwritten.
#[cfg(feature = "integration")]
#[test]
fn the_index_is_installed_only_under_its_lock() {
    let e = env();
    let index = e.git_dir().join("index");
    let lock = e.git_dir().join("index.lock");
    // Review 15895 P1: a git that owns the lock with its descriptor closed (waiting for its
    // editor): the lock is never removed, in either installation path.
    let owned = |what: &str| std::fs::write(&lock, what).unwrap();
    // Recovery path: stopped after the branch moved; the journal is kept, nothing changed.
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    owned("a git waiting for its editor");
    let before = std::fs::read(&index).unwrap();
    let err = e
        .trees
        .work_turn_end(&e.dir, &e.file, &rules())
        .now()
        .unwrap_err();
    assert!(err.to_string().contains("the journal is kept"), "{err}");
    assert_eq!(std::fs::read(&index).unwrap(), before, "left while locked");
    assert_eq!(
        std::fs::read_to_string(&lock).unwrap(),
        "a git waiting for its editor"
    );
    assert_eq!(e.record().committing.map(|j| j.commit), Some(made.clone()));
    assert_eq!(e.pushes(), 0);
    std::fs::remove_file(&lock).unwrap();
    assert!(
        e.turn_end().unwrap().pushed,
        "released: the journal is finished"
    );
    assert_eq!(e.status(), "");
    // Normal path: the branch does not move while the lock is someone else's.
    e.write("b.txt", "two\n");
    owned("another writer");
    let head = e.head();
    match e.checkpoint("B").unwrap_err() {
        Refused::Busy(why) => assert!(why.contains("locked by a running git"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.head(), head, "not committed");
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "another writer");
    assert_eq!(e.record().committing, None);
    std::fs::remove_file(&lock).unwrap();
    assert!(e.checkpoint("B").unwrap().commit.is_some());
    assert_eq!(e.status(), "");
}

/// Review 15895 P1: the journal stays through the final ancestry check: when that check
/// fails after the commit is installed, the commit stays journaled and pinned, and survives
/// a rewind and `gc --prune=now` until it is the recorded debt.
#[cfg(feature = "integration")]
#[test]
fn the_journal_stays_through_the_final_ancestry_check() {
    let e = env();
    e.flag("push-off", true);
    e.write("a.txt", "one\n");
    let owed = match e.turn_end().unwrap_err() {
        Refused::Push { local, .. } => local,
        other => panic!("{other:?}"),
    };
    e.write("b.txt", "two\n");
    e.flag("ancestry-off", true);
    assert!(
        e.trees
            .work_checkpoint(&e.dir, &e.file, "B", &rules())
            .now()
            .is_err()
    );
    let made = e.head();
    assert_ne!(made, owed);
    let rec = e.record();
    assert_eq!(rec.committing.map(|j| j.commit), Some(made.clone()));
    assert_eq!(rec.pending.as_deref(), Some(owed.as_str()));
    assert_eq!(e.owed_ref().as_deref(), Some(made.as_str()));
    e.git
        .run(&e.src(), ["reset", "--quiet", "--hard", &owed])
        .unwrap();
    e.git
        .run(&e.src(), ["reflog", "expire", "--expire=now", "--all"])
        .unwrap();
    e.git
        .run(&e.src(), ["gc", "--quiet", "--prune=now"])
        .unwrap();
    let object = format!("{made}^{{commit}}");
    assert!(
        e.git
            .output(&e.src(), ["cat-file", "-e", &object])
            .unwrap()
            .ok
    );
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains(&made), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.record().pending.as_deref(), Some(made.as_str()));
}

/// Review 15895 P1: the head a step adopts is pinned as it is read: a rewind and a gc
/// during the step cannot prune it before it is owed and pushed.
#[cfg(feature = "integration")]
#[test]
fn an_adopted_commit_is_pinned_as_it_is_read() {
    let e = env();
    let own = commit(&e.git, &e.src(), "a.txt", "one\n", "agent commit");
    e.on_diff(&format!(
        "{}env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{src}' reflog expire --expire=now --all\nenv -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{src}' gc --quiet --prune=now\n",
        e.move_branch(&e.file.start),
        src = e.src().display()
    ));
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (own.as_str(), true));
    assert_eq!(e.origin().as_deref(), Some(own.as_str()));
}

/// Review 15895 P1: a merge started while a recovery holds the index (here, during its
/// check that the tree holds the commit) cannot begin, so the replay and its cleanup do not
/// race it.
#[cfg(feature = "integration")]
#[test]
fn a_merge_cannot_start_while_a_recovery_holds_the_index() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
    e.write("c.txt", "side\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "side"])
        .unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    let parent = e.head();
    // Not the checked-out content's size: see the note at `stopped_at` (hgl-ai#864).
    e.write("c.txt", "ours, not base\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    e.git
        .run(&src, ["reset", "--quiet", "--soft", &parent])
        .unwrap();
    let tried = e.root.join("merge-exit");
    e.on_diff(&format!(
        "env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{}' merge side >/dev/null 2>'{}.err'; echo $? > '{}'\n",
        src.display(),
        tried.display(),
        tried.display()
    ));
    let done = e.turn_end().unwrap();
    let err = std::fs::read_to_string(tried.with_extension("err")).unwrap();
    assert_ne!(std::fs::read_to_string(&tried).unwrap().trim(), "0");
    assert!(
        err.contains("index.lock': File exists"),
        "the merge could not take the index lock: {err}"
    );
    assert!(!e.git_dir().join("MERGE_HEAD").exists());
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
    assert_eq!(e.status(), "");
}

/// Review 15787 P2: a submodule update under `diff.submodule=log`.
#[cfg(feature = "integration")]
#[test]
fn a_submodule_update_is_committed_whatever_diff_submodule_says() {
    let e = env();
    let src = e.src();
    let sub = src.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    e.git.run(&sub, ["init", "--quiet", "-b", "main"]).unwrap();
    commit(&e.git, &sub, "s.txt", "1\n", "s1");
    e.git
        .run(
            &e.root.join("work/task/src/.git"),
            ["config", "diff.submodule", "log"],
        )
        .unwrap();
    e.checkpoint("Add sub").unwrap();
    let tree = e.git.run(&src, ["ls-tree", "HEAD", "sub"]).unwrap();
    assert!(tree.starts_with("160000 "), "{tree}");
    commit(&e.git, &sub, "s.txt", "2\n", "s2");
    let done = e.checkpoint("Update sub").unwrap();
    assert!(done.commit.is_some() && done.pushed);
}

/// Review 15787 P1: a stopped merge commit whose conflict the user re-creates under the
/// same `MERGE_HEAD` (`checkout -m`): recovery does not quit that merge or touch its index.
#[cfg(feature = "integration")]
#[test]
fn a_conflict_recreated_under_the_same_merge_is_left_alone() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
    e.write("c.txt", "side\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "side"])
        .unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    // Not the checked-out content's size: see the note at `stopped_at` (hgl-ai#864).
    e.write("c.txt", "ours, not base\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "ours"])
        .unwrap();
    assert!(!e.git.output(&src, ["merge", "side"]).unwrap().ok);
    e.write("c.txt", "both\n");
    e.git.run(&src, ["add", "c.txt"]).unwrap();
    e.stopped_at(Until::Ref);
    let made = e.head();
    e.git
        .run(&src, ["checkout", "--quiet", "-m", "c.txt"])
        .unwrap();
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => assert_eq!(n.items, ["c.txt"]),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.head(), made);
    assert!(
        e.git_dir().join("MERGE_HEAD").is_file(),
        "the merge is kept"
    );
    let unmerged = e
        .git
        .run(&src, ["diff", "--name-only", "--diff-filter=U"])
        .unwrap();
    assert_eq!(unmerged, "c.txt\n", "its unmerged index is kept");
    assert_eq!(e.record().pending.as_deref(), Some(made.as_str()));
}

#[cfg(feature = "integration")]
impl Env {
    /// Run `script` once before the step's next git with `arg`.
    fn at(&self, arg: &str, script: &str) {
        std::fs::write(self.root.join(format!("at-{arg}")), script).unwrap();
    }
    /// A shell line running git in the checkout as a user would.
    fn user_git(&self, cmd: &str) -> String {
        format!(
            "env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{}' -c user.name=u -c user.email=u@example.invalid {cmd}\n",
            self.src().display()
        )
    }
    fn branch_tip(&self) -> String {
        self.rev(
            &self.src(),
            &format!("refs/heads/{}", self.file.local().unwrap()),
        )
    }
}

/// Review 16151/16264 P1: a checkout switch tried while the step reads its head and stages
/// cannot run (the step holds `index.lock` and `HEAD.lock`): the task branch's own tip and
/// tree are the ones committed and pushed.
#[cfg(feature = "integration")]
#[test]
fn a_switched_checkout_lends_neither_its_commit_nor_its_changes() {
    let e = env();
    let own = commit(&e.git, &e.src(), "a.txt", "one\n", "agent commit");
    e.git
        .run(&e.src(), ["branch", "side", &e.file.start])
        .unwrap();
    e.at("update-ref", &e.tried("checkout -q side", "tried-1"));
    let done = e.turn_end().unwrap();
    e.failed_on_a_lock("tried-1");
    assert_eq!((done.head.as_str(), done.pushed), (own.as_str(), true));
    let on = e.git.run(&e.src(), ["symbolic-ref", "HEAD"]).unwrap();
    assert_eq!(on.trim(), format!("refs/heads/{}", e.file.local().unwrap()));
    // While staging, too: a same-commit switch cannot run, the commit is the task tree's.
    e.git.run(&e.src(), ["branch", "-f", "side", &own]).unwrap();
    e.write("b.txt", "two\n");
    e.at("add", &e.tried("checkout -q side", "tried-2"));
    let done = e.checkpoint("B").unwrap();
    e.failed_on_a_lock("tried-2");
    assert_eq!(e.rev(&e.src(), &format!("{}^", done.head)), own);
    assert_eq!(e.branch_tip(), done.head);
    assert_eq!(e.status(), "");
    // A switch that needs only HEAD (`symbolic-ref`) runs while the step stages; the step,
    // verifying HEAD under `HEAD.lock` after the staging, writes nothing.
    e.write("c.txt", "three\n");
    let tip = e.branch_tip();
    e.at("add", &e.user_git("symbolic-ref HEAD refs/heads/side"));
    match e.checkpoint("C").unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("HEAD left the task branch"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.branch_tip(), tip, "nothing committed");
    assert_eq!(e.record().committing, None);
    let on = e.git.run(&e.src(), ["symbolic-ref", "HEAD"]).unwrap();
    assert_eq!(on.trim(), "refs/heads/side");
}

/// Review 16264 P1/P2: the one window where `HEAD.lock` is let go, the branch's
/// compare-and-set: HEAD switched there (at the same commit) fails the step with the
/// journal kept and the other branch's index untouched; back on the task branch, the next
/// step finishes the commit.
#[cfg(feature = "integration")]
#[test]
fn a_same_commit_switch_keeps_the_commit_out_of_the_other_index() {
    let e = env();
    let index = e.git_dir().join("index");
    e.git.run(&e.src(), ["branch", "side"]).unwrap();
    e.write("b.txt", "two\n");
    let before = std::fs::read(&index).unwrap();
    e.at(
        "--create-reflog",
        &e.user_git("symbolic-ref HEAD refs/heads/side"),
    );
    let err = e
        .trees
        .work_turn_end(&e.dir, &e.file, &rules())
        .now()
        .unwrap_err();
    assert!(err.to_string().contains("the journal is kept"), "{err}");
    let made = e.branch_tip();
    assert_eq!(
        std::fs::read(&index).unwrap(),
        before,
        "side's index untouched"
    );
    assert_eq!(e.record().committing.map(|j| j.commit), Some(made.clone()));
    assert_eq!(e.pushes(), 0);
    // Still off the branch: refused, the journal kept.
    assert!(matches!(e.turn_end().unwrap_err(), Refused::Blocked(_)));
    assert!(e.record().committing.is_some());
    let local = e.file.local().unwrap().to_string();
    e.git
        .run(
            &e.src(),
            ["symbolic-ref", "HEAD", &format!("refs/heads/{local}")],
        )
        .unwrap();
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
    assert_eq!(e.status(), "");
    assert_eq!(e.record().committing, None);
}

/// Review 16151/16264 P1: a switch tried while recovery holds the checkout cannot run;
/// recovery finishes the journaled commit on the task branch.
#[cfg(feature = "integration")]
#[test]
fn recovery_keeps_the_index_of_a_switched_checkout() {
    let e = env();
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    e.at("rev-parse", &e.tried("checkout -q -b side", "tried-3"));
    let done = e.turn_end().unwrap();
    e.failed_on_a_lock("tried-3");
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
    let on = e.git.run(&e.src(), ["symbolic-ref", "HEAD"]).unwrap();
    assert_eq!(on.trim(), format!("refs/heads/{}", e.file.local().unwrap()));
    assert_eq!(e.status(), "");
}

/// Review 16151/16264 P1: a merge abort tried while the step stages cannot run, and a merge
/// state that disappears in the branch move's window (not by git) leaves the index as it is.
#[cfg(feature = "integration")]
#[test]
fn an_aborted_merge_is_not_committed() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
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
    e.write("c.txt", "both\n");
    e.git.run(&src, ["add", "c.txt"]).unwrap();
    e.at("commit-tree", &e.tried("merge --abort", "tried-4"));
    let index = e.git_dir().join("index");
    let merge_head = e.git_dir().join("MERGE_HEAD");
    e.at(
        "--create-reflog",
        &format!("rm -f '{}'\n", merge_head.display()),
    );
    let before = std::fs::read(&index).unwrap();
    let done = e.turn_end().unwrap();
    e.failed_on_a_lock("tried-4");
    let parents = e
        .git
        .run(&src, ["rev-list", "--parents", "-n1", &done.head])
        .unwrap();
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "the merge, as staged"
    );
    assert_eq!(
        std::fs::read(&index).unwrap(),
        before,
        "not installed: its merge state went"
    );
}

/// Review 16151 P2: a step killed holding its own `index.lock` (here, before installing the
/// index) leaves that lock; the next step recovers it, and the commit is finished once.
#[cfg(feature = "integration")]
#[test]
fn a_steps_own_abandoned_index_lock_is_recovered() {
    let e = env();
    let lock = e.git_dir().join("index.lock");
    let head_lock = e.git_dir().join("HEAD.lock");
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Locked);
    let made = e.head();
    // Review 16264 P2: both locks the killed step held carry its mark from the moment
    // they appeared (published whole by a hard link).
    for l in [&lock, &head_lock] {
        assert!(
            is_marked(l),
            "{} left by the killed step, marked",
            l.display()
        );
    }
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
    assert!(!lock.exists() && !head_lock.exists());
    assert_eq!(e.status(), "");
    let again = e.turn_end().unwrap();
    assert_eq!((again.commit, again.pushed), (None, false));
    assert_eq!(e.pushes(), 1);
    // Git's own locks (an empty index.lock just created, a HEAD.lock naming a ref) are kept.
    for (l, text) in [(&lock, ""), (&head_lock, "ref: refs/heads/other\n")] {
        std::fs::write(l, text).unwrap();
        e.write("b.txt", "two\n");
        match e.checkpoint("B").unwrap_err() {
            Refused::Busy(why) => assert!(why.contains("locked by a running git"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read_to_string(l).unwrap(), text, "git's lock kept");
        std::fs::remove_file(l).unwrap();
    }
    assert!(e.checkpoint("B").unwrap().pushed);
}

/// Review 16151 P2: a merge made with `--autostash`: the commit's cleanup keeps the stashed
/// edit (in the stash list, as `git merge --quit` keeps it), and a later autostashing merge
/// runs.
#[cfg(feature = "integration")]
#[test]
fn a_merge_autostash_is_kept_in_the_stash_list() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.write("u.txt", "unrelated\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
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
    e.write("u.txt", "the user's edit\n");
    assert!(
        !e.git
            .output(&src, ["merge", "--autostash", "side"])
            .unwrap()
            .ok
    );
    assert!(e.git_dir().join("MERGE_AUTOSTASH").exists());
    e.write("c.txt", "both\n");
    e.git.run(&src, ["add", "c.txt"]).unwrap();
    let done = e.checkpoint("Merge side").unwrap();
    assert!(done.commit.is_some() && done.pushed);
    assert!(!e.git_dir().join("MERGE_AUTOSTASH").exists());
    let stashed = e
        .git
        .run(&src, ["stash", "show", "-p", "stash@{0}"])
        .unwrap();
    assert!(stashed.contains("+the user's edit"), "{stashed}");
    // A later autostashing merge is not blocked.
    e.git.run(&src, ["branch", "side2"]).unwrap();
    e.write("u.txt", "another edit\n");
    assert!(
        e.git
            .output(&src, ["merge", "--autostash", "side2"])
            .unwrap()
            .ok
    );
}

/// Review 16151 P2: recovery keeps the journal until every ancestry lookup the record needs
/// (against the owed and the pushed commit) succeeds.
#[cfg(feature = "integration")]
#[test]
fn recovery_keeps_the_journal_until_its_ancestry_lookups_succeed() {
    let e = env();
    e.write("a.txt", "one\n");
    let pushed = e.turn_end().unwrap().head;
    e.write("b.txt", "two\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    e.flag("ancestry-off", true);
    assert!(
        e.trees
            .work_turn_end(&e.dir, &e.file, &rules())
            .now()
            .is_err()
    );
    let rec = e.record();
    assert_eq!(rec.committing.map(|j| j.commit), Some(made.clone()));
    assert_eq!(rec.pushed.as_deref(), Some(pushed.as_str()));
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
}

#[cfg(feature = "integration")]
impl Env {
    /// A script that runs `cmd` as a user would and records its exit code in `<name>` and
    /// its stderr in `<name>.err`; and the check that it failed on one of git's locks.
    fn tried(&self, cmd: &str, name: &str) -> String {
        let out = self.root.join(name);
        format!(
            "{} 2>'{}.err'; echo $? > '{}'\n",
            self.user_git(cmd).trim_end(),
            out.display(),
            out.display()
        )
    }
    fn failed_on_a_lock(&self, name: &str) {
        let out = self.root.join(name);
        let code = std::fs::read_to_string(&out).unwrap();
        let err = std::fs::read_to_string(out.with_extension("err")).unwrap_or_default();
        assert_ne!(code.trim(), "0", "{name} ran: {err}");
        assert!(
            err.contains(".lock': File exists"),
            "{name} failed otherwise: {err}"
        );
    }
}

/// Review 16438 P1: a checkout already past its index write when the step starts (its
/// worktree and index are the other branch's; it is about to move HEAD) finishes while the
/// step stages: the step sees HEAD left the task branch and writes nothing.
#[cfg(feature = "integration")]
#[test]
fn a_checkout_in_flight_leaves_nothing_on_the_task_branch() {
    let e = env();
    let src = e.src();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
    commit(&e.git, &src, "side.txt", "side\n", "side");
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    let tip = e.branch_tip();
    // The checkout's first half: index and worktree are side's; HEAD not moved yet.
    e.git
        .run(&src, ["read-tree", "--reset", "-u", "side"])
        .unwrap();
    // Its second half, while the step stages.
    e.at("add", &e.user_git("symbolic-ref HEAD refs/heads/side"));
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("HEAD left the task branch"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.branch_tip(), tip, "side's tree is not on the task branch");
    assert_eq!((e.origin(), e.pushes()), (None, 0));
    assert_eq!(e.record().committing, None);
}

/// Review 16438 P1: an abort already past its index reset when the step starts (the merge's
/// changes gone from the tree, `MERGE_HEAD` not yet removed) finishes while the step stages:
/// the step sees the merge state changed and publishes no merge.
#[cfg(feature = "integration")]
#[test]
fn an_abort_in_flight_publishes_no_merge() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
    e.write("c.txt", "side\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "side"])
        .unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    e.write("o.txt", "ours\n");
    e.git.run(&src, ["add", "o.txt"]).unwrap();
    e.git
        .run(&src, ["commit", "--quiet", "-m", "ours"])
        .unwrap();
    let parent = e.head();
    assert!(
        e.git
            .output(&src, ["merge", "--no-commit", "side"])
            .unwrap()
            .ok
    );
    let pushed = e.pushes();
    // The abort's first half: index and worktree back at HEAD; MERGE_HEAD still there.
    e.git
        .run(&src, ["read-tree", "--reset", "-u", "HEAD"])
        .unwrap();
    assert!(e.git_dir().join("MERGE_HEAD").exists());
    // Its second half, while the step stages.
    let merge_head = e.git_dir().join("MERGE_HEAD");
    e.at("add", &format!("rm -f '{}'\n", merge_head.display()));
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("merge state changed"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.branch_tip(), parent, "no merge published");
    assert_eq!(e.pushes(), pushed);
}

#[cfg(feature = "integration")]
impl Env {
    /// The task branch's ref lock in the clone, as a git holding it would leave it.
    fn branch_ref_lock(&self) -> PathBuf {
        let p = self
            .root
            .join("work/task/src/.git/refs/heads")
            .join(format!("{}.lock", self.file.local().unwrap()));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        p
    }
}

/// Review 16438 P2: the branch's ref locked for a moment by another git when a step moves
/// it, from a replay or freshly: the journal is kept and the next step applies the exact
/// commit.
#[cfg(feature = "integration")]
#[test]
fn a_ref_lock_in_the_move_keeps_the_journal() {
    let e = env();
    let lock = e.branch_ref_lock();
    // Replay: never applied, then the ref locked as the recovery moves the branch.
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Journal);
    let journaled = e.record().committing.unwrap().commit;
    e.at("--create-reflog", &format!("touch '{}'\n", lock.display()));
    let err = e
        .trees
        .work_turn_end(&e.dir, &e.file, &rules())
        .now()
        .unwrap_err();
    assert!(err.to_string().contains("the journal is kept"), "{err}");
    assert_eq!(
        e.record().committing.map(|j| j.commit),
        Some(journaled.clone())
    );
    std::fs::remove_file(&lock).unwrap();
    let done = e.turn_end().unwrap();
    assert_eq!(
        (done.head.as_str(), done.pushed),
        (journaled.as_str(), true)
    );
    // Fresh: the ref locked as the step moves the branch.
    e.write("b.txt", "two\n");
    e.at("--create-reflog", &format!("touch '{}'\n", lock.display()));
    let err = e
        .trees
        .work_turn_end(&e.dir, &e.file, &rules())
        .now()
        .unwrap_err();
    assert!(err.to_string().contains("the journal is kept"), "{err}");
    let made = e.record().committing.unwrap().commit;
    std::fs::remove_file(&lock).unwrap();
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
    assert_eq!(e.pushes(), 2);
}

/// Review 16438 P2: a dead step's locks are reclaimed under `work.lock` at both entry
/// paths: a step that returns early (HEAD off the branch), and the turn start's refresh.
#[cfg(feature = "integration")]
#[test]
fn a_dead_steps_locks_are_reclaimed_at_both_entries() {
    let e = env();
    let locks = [
        e.git_dir().join("index.lock"),
        e.git_dir().join("HEAD.lock"),
    ];
    // A step returning early, HEAD off the task branch.
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Locked);
    assert!(locks.iter().all(|l| is_marked(l)));
    e.git.run(&e.src(), ["branch", "side"]).unwrap();
    std::fs::write(e.git_dir().join("HEAD"), "ref: refs/heads/side\n").unwrap();
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("HEAD is on branch side"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(
        locks.iter().all(|l| !l.exists()),
        "reclaimed before the early return"
    );
    // The turn start's refresh.
    let local = e.file.local().unwrap().to_string();
    e.git
        .run(
            &e.src(),
            ["symbolic-ref", "HEAD", &format!("refs/heads/{local}")],
        )
        .unwrap();
    e.write("b.txt", "two\n");
    e.stopped_at(Until::Locked);
    assert!(locks.iter().all(|l| is_marked(l)));
    e.trees.reclaim_step_locks(&e.dir).unwrap();
    assert!(
        locks.iter().all(|l| !l.exists()),
        "reclaimed by the refresh"
    );
    assert!(e.turn_end().unwrap().pushed);
}

/// A git process running in the checkout until [`Writer::finish`]: a checkout or abort
/// paused past its index write, as a still-active writer.
#[cfg(feature = "integration")]
struct Writer(std::process::Child);

#[cfg(feature = "integration")]
impl Writer {
    fn start(e: &Env) -> Writer {
        Writer(
            std::process::Command::new("git")
                .current_dir(e.src())
                .args(["cat-file", "--batch"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
    fn finish(mut self) {
        drop(self.0.stdin.take());
        self.0.wait().unwrap();
    }
}

#[cfg(feature = "integration")]
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Review 16601 P1: a checkout still running through the whole step (index and worktree
/// already the other branch's, HEAD not moved yet): the step publishes nothing and is
/// deferred; after the writer finishes, the remote has nothing of the other branch.
#[cfg(feature = "integration")]
#[test]
fn a_checkout_still_running_through_the_step_is_deferred() {
    let e = env();
    let src = e.src();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
    commit(&e.git, &src, "side.txt", "side\n", "side");
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    let tip = e.branch_tip();
    e.git
        .run(&src, ["read-tree", "--reset", "-u", "side"])
        .unwrap();
    let writer = Writer::start(&e);
    match e.turn_end().unwrap_err() {
        Refused::Busy(why) => assert!(why.contains("running in the checkout"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.branch_tip(), tip);
    assert_eq!(e.record().committing, None);
    assert_eq!((e.origin(), e.pushes()), (None, 0));
    // The writer finishes: HEAD moves to side.
    writer.finish();
    e.git
        .run(&src, ["symbolic-ref", "HEAD", "refs/heads/side"])
        .unwrap();
    match e.turn_end().unwrap_err() {
        Refused::Blocked(why) => assert!(why.contains("HEAD is on branch side"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.branch_tip(), tip);
    assert_eq!(
        (e.origin(), e.pushes()),
        (None, 0),
        "the remote has nothing of side"
    );
}

/// Review 16601 P1: an abort still running through the whole step (the merge's changes
/// already gone, `MERGE_HEAD` not yet dropped): the step publishes no merge and is
/// deferred; after the writer finishes, the remote holds no merge.
#[cfg(feature = "integration")]
#[test]
fn an_abort_still_running_through_the_step_is_deferred() {
    let e = env();
    let src = e.src();
    e.write("c.txt", "base\n");
    e.checkpoint("Base").unwrap();
    e.git.run(&src, ["branch", "side"]).unwrap();
    e.git.run(&src, ["checkout", "--quiet", "side"]).unwrap();
    e.write("c.txt", "side\n");
    e.git
        .run(&src, ["commit", "--quiet", "-am", "side"])
        .unwrap();
    e.git
        .run(&src, ["checkout", "--quiet", e.file.local().unwrap()])
        .unwrap();
    e.write("o.txt", "ours\n");
    e.checkpoint("Ours").unwrap();
    let parent = e.head();
    assert_eq!(e.origin().as_deref(), Some(parent.as_str()));
    assert!(
        e.git
            .output(&src, ["merge", "--no-commit", "side"])
            .unwrap()
            .ok
    );
    let pushed = e.pushes();
    e.git
        .run(&src, ["read-tree", "--reset", "-u", "HEAD"])
        .unwrap();
    let writer = Writer::start(&e);
    match e.turn_end().unwrap_err() {
        Refused::Busy(why) => assert!(why.contains("running in the checkout"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.branch_tip(), parent);
    assert_eq!(e.pushes(), pushed);
    // The writer finishes: the merge is dropped.
    writer.finish();
    std::fs::remove_file(e.git_dir().join("MERGE_HEAD")).unwrap();
    let done = e.turn_end().unwrap();
    assert_eq!((done.commit, done.head.as_str()), (None, parent.as_str()));
    assert_eq!(
        e.origin().as_deref(),
        Some(parent.as_str()),
        "no merge on the remote"
    );
    assert_eq!(e.pushes(), pushed);
}

/// Review 16601 P1: a recovery defers too while a git runs in the checkout, keeping the
/// journal; once it ends, the journaled commit is applied and pushed.
#[cfg(feature = "integration")]
#[test]
fn a_running_git_defers_recovery_with_the_journal_kept() {
    let e = env();
    e.write("a.txt", "one\n");
    e.stopped_at(Until::Ref);
    let made = e.head();
    let writer = Writer::start(&e);
    let err = e
        .trees
        .work_turn_end(&e.dir, &e.file, &rules())
        .now()
        .unwrap_err();
    assert!(err.to_string().contains("the journal is kept"), "{err}");
    assert_eq!(e.record().committing.map(|j| j.commit), Some(made.clone()));
    assert_eq!(e.pushes(), 0);
    writer.finish();
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
}

/// Review 16722 P1 (Linux): a step outside the bridge's PID namespace (a sandboxed
/// command's own), or given none, cannot see every git writer: fresh publication and a
/// journal replay both defer, nothing published, the journal kept.
#[cfg(feature = "integration")]
#[cfg(target_os = "linux")]
#[test]
fn a_step_outside_the_bridges_pid_namespace_defers() {
    let e = env();
    for ns in [Some("pid:[1]".to_string()), None] {
        let mut r = rules();
        r.pid_ns = ns;
        e.write("a.txt", "one\n");
        match e
            .trees
            .work_checkpoint(&e.dir, &e.file, "A", &r)
            .now()
            .unwrap()
            .unwrap_err()
        {
            Refused::Blocked(why) => assert!(why.contains("PID namespace"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(e.head(), e.file.start, "nothing committed");
        assert_eq!(e.pushes(), 0);
    }
    e.stopped_at(Until::Ref);
    let made = e.head();
    let mut r = rules();
    r.pid_ns = Some("pid:[1]".into());
    let err = e
        .trees
        .work_turn_end(&e.dir, &e.file, &r)
        .now()
        .unwrap_err();
    assert!(err.to_string().contains("the journal is kept"), "{err}");
    assert_eq!(e.record().committing.map(|j| j.commit), Some(made.clone()));
    assert_eq!(e.pushes(), 0);
    // In the bridge's own namespace: published.
    let done = e.turn_end().unwrap();
    assert_eq!((done.head.as_str(), done.pushed), (made.as_str(), true));
}

/// hgl-ai#2992: a forge that takes the connection and never answers.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_push_with_no_answer_ends_whole_at_its_limit_and_stays_owed() {
    use std::io::BufRead as _;
    let e = env();
    for name in ["line", "never"] {
        let made = std::process::Command::new("mkfifo")
            .arg(e.root.join(name))
            .status();
        assert!(made.unwrap().success());
    }
    // The child and its parent keep the line open, so its end is the whole group's.
    let r = e.root.display();
    e.at(
        "push",
        &format!("exec 3>'{r}/line'; cat '{r}/never' & echo up >&3; wait\n"),
    );
    e.write("a.txt", "one\n");
    let line = e.root.join("line");
    let clock = async {
        let up = tokio::task::spawn_blocking(move || {
            let mut line = std::io::BufReader::new(std::fs::File::open(line).unwrap());
            let mut up = String::new();
            line.read_line(&mut up).unwrap();
            assert_eq!(up, "up\n");
            line
        });
        let line = up.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(600)).await;
        line
    };
    let rules = rules();
    let (out, mut line) = tokio::join!(e.trees.work_turn_end(&e.dir, &e.file, &rules), clock);
    let why = out.unwrap_err().to_string();
    assert!(
        why.contains("push")
            && why.ends_with("no answer within 600s: [roles] forge_answer is 600s"),
        "{why}"
    );
    assert_eq!(line.read_line(&mut String::new()).unwrap(), 0);
    let rec = e.record();
    assert_eq!((rec.pending, rec.pushed), (Some(e.head()), None));
    assert_eq!(e.pushes(), 0);

    tokio::time::resume();
    let done = e.trees.work_turn_end(&e.dir, &e.file, &rules).await;
    assert!(done.unwrap().unwrap().pushed);
    assert_eq!((e.pushes(), e.record().pending), (1, None));
}

/// hgl-ai#2991: a role that died between its merge and the launch. No model saw the merge,
/// so nothing of it is committed as somebody's work, wherever the merge stopped.
#[cfg(feature = "integration")]
#[test]
fn a_merge_that_no_model_was_shown_is_undone() {
    let e = env();
    e.write("both.txt", "ours\n");
    e.turn_end().unwrap();
    let before = e.head();
    commit(&e.git, &e.seed, "both.txt", "theirs\n", "main moved");
    std::fs::create_dir(e.seed.join("on-main")).unwrap();
    let base = commit(&e.git, &e.seed, "on-main/new.txt", "theirs\n", "again");
    e.git
        .run(&e.seed, ["push", "-q", "origin", "main"])
        .unwrap();
    e.trees.on_main(&base).now().unwrap();
    for stopped_inside in [false, true] {
        let merged = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap();
        assert_eq!(merged, Merged::Yes);
        let (at, conflicts) = e.trees.merging(&e.dir).unwrap().unwrap();
        assert_eq!((at, conflicts.len()), (base.clone(), 1));
        assert_eq!(conflicts[0].kind, "both sides added it");
        assert!(conflicts[0].marked && !conflicts[0].pin);
        if stopped_inside {
            // Files written, and no index or merge state yet.
            std::fs::remove_file(e.git_dir().join("MERGE_HEAD")).unwrap();
            e.git.run(&e.src(), ["read-tree", "HEAD"]).unwrap();
        }
        e.trees.drop_merge(&e.dir).unwrap();
        assert!(!e.src().join("on-main").exists());
        assert_eq!((e.head(), e.status()), (before.clone(), String::new()));
        assert_eq!(e.record().merging, None);
    }

    // Once shown, an untouched one goes until a run accepted it, and never a changed one.
    let shown = |accepted| {
        e.trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap();
        let mut rec = e.record();
        let merging = rec.merging.as_mut().unwrap();
        (merging.shown, merging.accepted) = (true, accepted);
        write_work(&e.dir, &rec).unwrap();
        e.trees.drop_merge(&e.dir).unwrap();
        e.record().merging.is_some()
    };
    assert!(!shown(false));
    assert_eq!((e.head(), e.status()), (before.clone(), String::new()));
    assert!(shown(true));
    let mut rec = e.record();
    rec.merging.as_mut().unwrap().accepted = false;
    write_work(&e.dir, &rec).unwrap();
    e.write("both.txt", "settled\n");
    e.trees.drop_merge(&e.dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(e.src().join("both.txt")).unwrap(),
        "settled\n"
    );
    let done = e.turn_end().unwrap();
    let parents = e
        .git
        .run(&e.src(), ["show", "-s", "--format=%P", &done.head])
        .unwrap();
    assert_eq!(parents.trim(), format!("{before} {base}"));
    assert_eq!((e.status(), e.record().merging), (String::new(), None));
}

/// hgl-ai#4572: Git would remove these, with what they hold, to write the file.
#[test]
fn a_file_is_not_put_back_over_what_else_stands_there() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path();
    std::fs::create_dir_all(src.join("a/dir")).unwrap();
    std::fs::write(src.join("a/file"), "x").unwrap();
    std::os::unix::fs::symlink("a", src.join("link")).unwrap();
    for (file, way) in [
        ("a/file", None),
        ("a/new", None),
        ("no/such/file", None),
        ("link", None),
        ("a", Some("a")),
        ("a/dir", Some("a/dir")),
        ("a/file/b/c", Some("a/file")),
        ("link/file", Some("link")),
    ] {
        assert_eq!(
            obstacle(src, Path::new(file)).unwrap().as_deref(),
            way,
            "{file}"
        );
    }
}

/// hgl-ai#4572: nothing is changed for a command that is gone, or beside another step.
#[cfg(feature = "integration")]
#[test]
fn a_merge_begins_again_only_while_it_is_wanted_and_no_step_runs() {
    let e = env();
    e.write("both.txt", "ours\n");
    e.turn_end().unwrap();
    let base = commit(&e.git, &e.seed, "both.txt", "theirs\n", "main moved");
    e.git
        .run(&e.seed, ["push", "-q", "origin", "main"])
        .unwrap();
    e.trees.on_main(&base).now().unwrap();
    e.trees
        .merge_main(&e.dir, &base, MergeFor::SentBack)
        .unwrap();
    let text = || std::fs::read_to_string(e.src().join("both.txt")).unwrap();
    let merged = text();
    e.write("both.txt", "spoiled\n");
    let record = e.record();
    // The command goes away during the last Git command before the first change.
    let gone = e.root.join("gone");
    for (file, last) in [(None, "write-tree"), (Some("both.txt"), "ls-tree")] {
        e.at(last, &format!(": >'{}'\n", gone.display()));
        let why = e.trees.merge_again(&e.dir, file, || !gone.exists());
        let why = why.unwrap_err().to_string();
        assert!(why.contains("the command that asked is gone"), "{why}");
        std::fs::remove_file(&gone).unwrap();
        let step = WorkLock::take(&e.dir, Duration::ZERO).unwrap();
        let why = e.trees.merge_again(&e.dir, file, || true).unwrap_err();
        assert!(why.to_string().contains("held by another step"), "{why}");
        drop(step);
        assert_eq!((text(), e.record()), ("spoiled\n".into(), record.clone()));
    }
    for file in [Some("both.txt"), None] {
        e.write("both.txt", "spoiled\n");
        let left = e.trees.merge_again(&e.dir, file, || true).unwrap();
        assert_eq!((left.len(), text()), (1, merged.clone()), "{file:?}");
    }
    assert!(e.record().merging.unwrap().shown);
}

#[cfg(feature = "integration")]
impl Env {
    /// The branch and main with a submodule at `dep`, checked out at the first of two commits.
    fn with_dep(&self) -> (String, String) {
        let dep = self.src().join("dep");
        std::fs::create_dir(&dep).unwrap();
        self.git
            .run(&dep, ["init", "--quiet", "-b", "main"])
            .unwrap();
        let old = commit(&self.git, &dep, "s.txt", "1\n", "s1");
        let new = commit(&self.git, &dep, "s.txt", "2\n", "s2");
        self.git
            .run(&dep, ["checkout", "--quiet", "--detach", &old])
            .unwrap();
        self.turn_end().unwrap();
        for args in [
            ["fetch", "--quiet", "origin", self.branch()],
            ["merge", "--quiet", "--ff-only", "FETCH_HEAD"],
        ] {
            self.git.run(&self.seed, args).unwrap();
        }
        (old, new)
    }
    /// Commit what the seed's index has, or its last commit, as origin's main.
    fn land(&self, staged: &[&str]) -> String {
        if !staged.is_empty() {
            self.git.run(&self.seed, staged).unwrap();
            self.git
                .run(&self.seed, ["commit", "--quiet", "-m", "main moved"])
                .unwrap();
        }
        self.git
            .run(&self.seed, ["push", "--quiet", "origin", "main"])
            .unwrap();
        let base = self.rev(&self.seed, "HEAD");
        self.trees.on_main(&base).now().unwrap();
        base
    }
    /// Main's merge as a model was shown it.
    fn shown(&self, base: &str) {
        let merged = self
            .trees
            .merge_main(&self.dir, base, MergeFor::SentBack)
            .unwrap();
        assert_eq!(merged, Merged::Yes);
        let mut rec = self.record();
        rec.merging.as_mut().unwrap().shown = true;
        write_work(&self.dir, &rec).unwrap();
    }
    fn ready(&self) -> std::result::Result<(), String> {
        let head = self.head();
        self.trees.check_ready(&self.dir, &self.file, &head).now()
    }
}

/// hgl-ai#4661: a run that failed can have put something else in the submodule's place.
#[cfg(feature = "integration")]
#[test]
fn a_merge_is_not_undone_over_what_replaced_a_submodule() {
    let e = env();
    let (old, new) = e.with_dep();
    let pin = format!("160000,{new},dep");
    let base = e.land(&["update-index", "--cacheinfo", &pin]);
    e.shown(&base);
    assert_eq!(e.record().behind, Behind::from([("dep".into(), old)]));
    // Untouched, it goes, with its pin, also where Git is told to pass over submodules.
    let git = |args: &[&str]| e.git.run(&e.src(), args).unwrap();
    git(&["config", "diff.ignoreSubmodules", "all"]);
    e.trees.drop_merge(&e.dir).unwrap();
    git(&["config", "--unset", "diff.ignoreSubmodules"]);
    assert_eq!((e.record().merging, e.status()), (None, String::new()));

    e.shown(&base);
    let dep = e.src().join("dep");
    std::fs::remove_dir_all(&dep).unwrap();
    std::fs::write(&dep, "mine\n").unwrap();
    e.trees.drop_merge(&e.dir).unwrap();
    assert!(e.record().merging.is_some());
    assert_eq!(std::fs::read_to_string(&dep).unwrap(), "mine\n");
}

/// hgl-ai#4661: undoing a later merge would delete the untracked repository.
#[cfg(feature = "integration")]
#[test]
fn no_merge_begins_over_the_directory_of_a_submodule_that_main_removed() {
    let e = env();
    e.with_dep();
    let base = e.land(&["update-index", "--force-remove", "dep"]);
    e.shown(&base);
    e.turn_end().unwrap();
    let listed = e.git.run(&e.src(), ["ls-tree", "HEAD", "dep"]).unwrap();
    assert_eq!(listed, "");
    e.ready().unwrap();

    commit(&e.git, &e.seed, "more.txt", "more\n", "main moved again");
    let base = e.land(&[]);
    let before = e.head();
    let merged = e.trees.merge_main(&e.dir, &base, MergeFor::Ready).unwrap();
    assert!(
        matches!(&merged, Merged::No(why) if why.contains("without a commit")),
        "{merged:?}"
    );
    e.trees.drop_merge(&e.dir).unwrap();
    assert_eq!(e.head(), before);
    assert!(e.src().join("dep/.git").is_dir() && e.src().join("dep/s.txt").is_file());
}

/// hgl-ai#4921: a file over the limit can be more than the memory holds.
#[cfg(feature = "integration")]
#[test]
fn a_merge_s_mark_check_reads_a_hidden_file_but_none_over_the_size_limit() {
    let e = env();
    commit(&e.git, &e.seed, "more.txt", "more\n", "main moved");
    let base = e.land(&[]);
    e.shown(&base);
    let read = e.root.join("read");
    // The command that reads a hidden file's blob.
    e.at("blob", &format!(": >'{}'\n", read.display()));
    e.write("big.bin", &"\0".repeat(65));
    match e.turn_end().unwrap_err() {
        Refused::Size(n) => assert_eq!(n.items, ["big.bin (65 bytes)"]),
        other => panic!("{other:?}"),
    }
    let (rules, until) = (rules(), Until::BeforeRepair);
    let step = e.trees.work_step(&e.dir, &e.file, None, &rules, until);
    assert_eq!(step.now().unwrap().unwrap().commit, None);
    assert!(!read.exists());

    std::fs::remove_file(e.src().join("big.bin")).unwrap();
    e.write("small.bin", "\0\n<<<<<<< lost\n");
    match e.turn_end().unwrap_err() {
        Refused::Conflict(n) => assert_eq!(n.items, ["small.bin:2"]),
        other => panic!("{other:?}"),
    }
    assert!(read.exists());
}

/// hgl-ai#4661: only the directory may differ from the head, and not the index.
#[cfg(feature = "integration")]
#[test]
fn a_pin_staged_over_a_merged_one_is_a_change_to_the_ready_check() {
    let e = env();
    let (_, new) = e.with_dep();
    let pin = format!("160000,{new},dep");
    let base = e.land(&["update-index", "--cacheinfo", &pin]);
    e.shown(&base);
    e.turn_end().unwrap();
    assert_eq!(e.rev(&e.src(), "HEAD:dep"), new);
    e.ready().unwrap();

    let other = format!("160000,{},dep", "c".repeat(40));
    e.git
        .run(&e.src(), ["update-index", "--cacheinfo", &other])
        .unwrap();
    let why = e.ready().unwrap_err();
    assert!(why.contains("1 uncommitted change"), "{why}");
}

fn run_with_swap_hook<T>(hook: impl FnMut(SwapPoint<'_>) + 'static, run: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            ON_SWAP.with(|h| *h.borrow_mut() = None);
        }
    }
    ON_SWAP.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    let _clear = Clear;
    run()
}

fn prepare_stage(git_dir: &std::path::Path, files: &[(&str, &[u8], &[u8])]) -> LabelStage {
    let stage = LabelStage::new(git_dir).unwrap();
    for (rel, expected, labeled) in files {
        let exp = stage.expected.join(rel);
        let lab = stage.labeled.join(rel);
        if let Some(p) = exp.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        if let Some(p) = lab.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&exp, expected).unwrap();
        std::fs::write(&lab, labeled).unwrap();
    }
    stage
}

fn swap(
    src: &std::path::Path,
    dir: &std::path::Path,
    rec: &mut WorkRecord,
    stage: &LabelStage,
    paths: &[&[u8]],
) -> Result<Labeled> {
    replace_labeled_files(src, dir, rec, stage, paths)
}

fn merging_record() -> WorkRecord {
    WorkRecord {
        merging: Some(Merging {
            base: "a1".repeat(20),
            tree: None,
            shown: false,
            accepted: false,
            undoing: false,
            restoring: None,
            head: None,
            labeled: None,
            dirty: BTreeSet::new(),
            ignored: vec![],
            sizes: None,
        }),
        ..Default::default()
    }
}

/// hgl-ai#5681: untouched regular files (including nested, executable, and many files) are
/// replaced, while modified bytes, mode changes, deletions, non-regular or symlinked paths
/// are preserved and marked dirty.
#[test]
fn replace_labeled_files_replaces_untouched_and_preserves_changes() {
    use std::os::unix::fs::PermissionsExt;

    // Happy path: regular file + nested executable file.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(src.join("dir")).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("both.txt"), b"orig\n").unwrap();
        std::fs::write(src.join("dir/run.sh"), b"orig-sh\n").unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("both.txt", b"orig\n", b"labeled\n"),
                ("dir/run.sh", b"orig-sh\n", b"labeled-sh\n"),
            ],
        );
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(src.join("dir/run.sh"), exec.clone()).unwrap();
        let exp_sh = stage.expected.join("dir/run.sh");
        std::fs::set_permissions(exp_sh, exec.clone()).unwrap();
        let lab_sh = stage.labeled.join("dir/run.sh");
        std::fs::set_permissions(lab_sh, exec).unwrap();
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice(), b"dir/run.sh".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Done);
        assert_eq!(std::fs::read(src.join("both.txt")).unwrap(), b"labeled\n");
        let got = std::fs::read(src.join("dir/run.sh")).unwrap();
        assert_eq!(got, b"labeled-sh\n");
        let mode = std::fs::metadata(src.join("dir/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert!(rec.merging.as_ref().unwrap().restoring.is_none());
        assert!(rec.merging.as_ref().unwrap().dirty.is_empty());
        cleanup_archived(dir.path(), &mut rec).unwrap();
        assert!(!dir.path().join(aside::HELD).exists());
    }

    // Executable mode change (`chmod +x` on a 100644 file) is detected and preserved.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("both.txt"), b"orig\n").unwrap();
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(src.join("both.txt"), exec).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        let mode = std::fs::metadata(src.join("both.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(std::fs::read(src.join("both.txt")).unwrap(), b"orig\n");
        let dirty = &rec.merging.as_ref().unwrap().dirty;
        assert!(dirty.contains(&path_key(b"both.txt")));
    }

    // Same-length and different-length concurrent edits are preserved.
    for edited in [&b"mine\n"[..], &b"longer edit\n"[..]] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("both.txt"), edited).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert_eq!(std::fs::read(src.join("both.txt")).unwrap(), edited);
        let dirty = &rec.merging.as_ref().unwrap().dirty;
        assert!(dirty.contains(&path_key(b"both.txt")));
    }

    // Deleted file is not recreated.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert!(!src.join("both.txt").exists());
    }

    // Symlink in place of file is never followed or overwritten.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        let outside = dir.path().join("outside.txt");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(&outside, b"orig\n").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("both.txt")).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert!(
            src.join("both.txt")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"orig\n");
    }

    // Directory in place of file is preserved with its contents.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(src.join("both.txt")).unwrap();
        std::fs::write(src.join("both.txt/note"), b"keep\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert_eq!(std::fs::read(src.join("both.txt/note")).unwrap(), b"keep\n");
    }

    // Symlink ancestor pointing outside checkout is rejected.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("both.txt"), b"orig\n").unwrap();
        std::os::unix::fs::symlink(&outside_dir, src.join("sub")).unwrap();
        let stage = prepare_stage(&git_dir, &[("sub/both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"sub/both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("sub/both.txt".into()));
        assert_eq!(
            std::fs::read(outside_dir.join("both.txt")).unwrap(),
            b"orig\n"
        );
    }

    // Symlink checkout root is rejected without touching the target.
    {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let git_dir = dir.path().join("git");
        let link = dir.path().join("src");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(real.join("both.txt"), b"orig\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        assert!(swap(&link, dir.path(), &mut rec, &stage, &paths).is_err());
        assert_eq!(std::fs::read(real.join("both.txt")).unwrap(), b"orig\n");
    }

    // Bounded descriptors and streaming comparison: 600 conflicts succeed in one pass.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let stage = LabelStage::new(&git_dir).unwrap();
        let names: Vec<String> = (0..600).map(|i| format!("f{i}.txt")).collect();
        for name in &names {
            std::fs::write(src.join(name), b"orig\n").unwrap();
            std::fs::write(stage.expected.join(name), b"orig\n").unwrap();
            std::fs::write(stage.labeled.join(name), b"lab\n").unwrap();
        }
        let paths: Vec<&[u8]> = names.iter().map(|n| n.as_bytes()).collect();
        let mut rec = merging_record();
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Done);
        assert_eq!(std::fs::read(src.join("f0.txt")).unwrap(), b"lab\n");
        assert_eq!(std::fs::read(src.join("f599.txt")).unwrap(), b"lab\n");
    }
}

/// hgl-ai#5681: mid-swap races never overwrite placed edits, never delete unrestored moves
/// or open-fd edits, recover across crashes via `Aside`, and reject moved parent directories.
#[test]
fn replace_labeled_files_preserves_mid_swap_races_and_recovers() {
    use std::io::{Seek as _, Write as _};

    // 1. In-place edit to already-placed `a.txt` + fresh `b.txt` at BeforePlace(b.txt):
    // neither `a.txt` nor `b.txt` is overwritten.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", b"orig-a\n", b"lab-a\n"),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let a_path = src.join("a.txt");
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let res = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforePlace(b"b.txt") {
                    let mut f = std::fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&a_path)
                        .unwrap();
                    f.write_all(b"edited-a\n").unwrap();
                    std::fs::write(&b_path, b"created-b\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap(),
        );
        assert_eq!(res, Labeled::Changed("b.txt".into()));
        assert_eq!(std::fs::read(src.join("a.txt")).unwrap(), b"edited-a\n");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"created-b\n");
        assert!(rec.merging.as_ref().unwrap().restoring.is_none());
    }

    // 2. Directory with note moved aside + recreated `b.txt` blocks restore: directory and
    // note are kept durably in `<dir>/undo` and reported instead of deleted.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("b.txt", b"orig-b\n", b"lab-b\n")]);
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"b.txt".as_slice()];
        let err = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforeMove(b"b.txt") {
                    std::fs::remove_file(&b_path).unwrap();
                    std::fs::create_dir(&b_path).unwrap();
                    std::fs::write(b_path.join("note"), b"keep\n").unwrap();
                } else if pt == SwapPoint::AfterMove(b"b.txt") {
                    std::fs::write(&b_path, b"recreated\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err(),
        );
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"b.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"recreated\n");
        assert_eq!(std::fs::read(held.join("note")).unwrap(), b"keep\n");
        assert!(rec.merging.as_ref().unwrap().restoring.is_some());
    }

    // 3. Open-fd edit to `a.txt` right after placing `a.txt`: caught immediately before
    // moving on to `b.txt`, kept durably in `<dir>/undo`, and neither `a.txt` nor `b.txt`
    // is overwritten.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let mut open_a = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("a.txt"))
            .unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", b"orig-a\n", b"lab-a\n"),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let err = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::AfterPlace(b"a.txt") {
                    open_a.set_len(0).unwrap();
                    open_a.seek(std::io::SeekFrom::Start(0)).unwrap();
                    open_a.write_all(b"open-fd-a\n").unwrap();
                    open_a.flush().unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err(),
        );
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"a.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        assert_eq!(std::fs::read(&held).unwrap(), b"open-fd-a\n");
        assert_eq!(std::fs::read(src.join("a.txt")).unwrap(), b"lab-a\n");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"orig-b\n");
    }

    // 4. Open-fd edit + fresh file at BeforePlace(b.txt): both copies survive.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let mut open_b = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("b.txt"))
            .unwrap();
        let stage = prepare_stage(&git_dir, &[("b.txt", b"orig-b\n", b"lab-b\n")]);
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"b.txt".as_slice()];
        let err = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforePlace(b"b.txt") {
                    open_b.set_len(0).unwrap();
                    open_b.seek(std::io::SeekFrom::Start(0)).unwrap();
                    open_b.write_all(b"open-fd-b\n").unwrap();
                    open_b.flush().unwrap();
                    std::fs::write(&b_path, b"fresh-b\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err(),
        );
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"b.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        assert_eq!(std::fs::read(&held).unwrap(), b"open-fd-b\n");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"fresh-b\n");
    }

    // 5. Crash between move-aside and place: `clear_private_indexes` does not delete
    // `<dir>/undo`, and `Aside::give_back` recovers the moved edit from `work.json`.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("b.txt", b"orig-b\n", b"lab-b\n")]);
        let stage_dir = stage.root.clone();
        std::mem::forget(stage);
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"b.txt".as_slice()];
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with_swap_hook(
                move |pt| {
                    if pt == SwapPoint::BeforeMove(b"b.txt") {
                        std::fs::write(&b_path, b"edited-crash\n").unwrap();
                    } else if pt == SwapPoint::AfterMove(b"b.txt") {
                        panic!("simulated stop after move-aside");
                    }
                },
                || {
                    let tmp_stage = LabelStage {
                        expected: stage_dir.join("expected"),
                        labeled: stage_dir.join("labeled"),
                        root: stage_dir.clone(),
                    };
                    let _ = swap(&src, dir.path(), &mut rec, &tmp_stage, &paths);
                    std::mem::forget(tmp_stage);
                },
            );
        }));
        clear_private_indexes(&git_dir);
        assert!(!stage_dir.exists());
        let saved = read_work(dir.path()).unwrap();
        let restoring = saved.merging.unwrap().restoring;
        assert!(restoring.is_some());
        let aside = Aside::new(&src, dir.path(), restoring).unwrap();
        let touched = BTreeSet::from([b"b.txt".to_vec()]);
        let mut mismatched = BTreeSet::new();
        aside.give_back(&touched, &mut mismatched).unwrap();
        assert_eq!(mismatched, touched);
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"edited-crash\n");
    }

    // 5b. Multi-chunk conflict with an open writer still holding the original descriptor:
    // on Linux `F_SETLEASE(F_RDLCK)` refuses to unlink the moved inode while any writer
    // remains open, so writes to chunk 1 even after `swap` still land on `<dir>/undo/<name>`.
    #[cfg(target_os = "linux")]
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let big_orig = vec![b'a'; 24 * 1024];
        let big_lab = vec![b'l'; 24 * 1024];
        std::fs::write(src.join("a.txt"), &big_orig).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let mut open_a = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("a.txt"))
            .unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", &big_orig, &big_lab),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let err = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err();
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"a.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        open_a.seek(std::io::SeekFrom::Start(0)).unwrap();
        open_a.write_all(b"chunk1-edit\n").unwrap();
        open_a.flush().unwrap();
        drop(open_a);
        let saved = std::fs::read(&held).unwrap();
        assert!(saved.starts_with(b"chunk1-edit\n"));
        assert_eq!(std::fs::read(src.join("a.txt")).unwrap(), big_lab);
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"orig-b\n");
    }

    // 5e. Non-lease fallback archives into `<dir>/tmp/orig.<name>*` tracked in
    // `WorkRecord.archived` and detects post-swap writes during `cleanup_archived`.
    #[cfg(target_os = "linux")]
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        let mut open_a = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("a.txt"))
            .unwrap();
        let stage = prepare_stage(&git_dir, &[("a.txt", b"orig-a\n", b"lab-a\n")]);
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice()];
        let res = aside::run_without_lease(|| swap(&src, dir.path(), &mut rec, &stage, &paths));
        assert_eq!(res.unwrap(), Labeled::Done);
        let archived = &rec.archived;
        assert_eq!(archived.len(), 1);
        let (arch_name, _) = archived.iter().next().unwrap();
        let arch_path = dir.path().join(aside::ARCHIVES).join(arch_name);
        assert!(arch_path.exists());
        // Write through the original fd AFTER `swap` returned `Done`.
        open_a.set_len(0).unwrap();
        open_a.seek(std::io::SeekFrom::Start(0)).unwrap();
        open_a.write_all(b"after-swap-fallback\n").unwrap();
        open_a.flush().unwrap();
        drop(open_a);
        let err = check_archived(dir.path(), &rec).unwrap_err().to_string();
        assert!(err.contains(&arch_path.display().to_string()), "{err}");
        let err = cleanup_archived(dir.path(), &mut rec)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&arch_path.display().to_string()), "{err}");
        assert_eq!(std::fs::read(&arch_path).unwrap(), b"after-swap-fallback\n");
    }

    // 5f. Malformed archive names in `work.json` are rejected without touching outside the archive directory.
    {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("outside-sentinel");
        std::fs::write(&sentinel, b"precious\n").unwrap();
        std::fs::create_dir_all(dir.path().join(aside::HELD)).unwrap();
        let mut rec = merging_record();
        rec.archived.insert(
            "../outside-sentinel".into(),
            Archived {
                path: "both.txt".into(),
                print: "file deadbeef".into(),
            },
        );
        assert!(check_archived(dir.path(), &rec).is_err());
        assert!(cleanup_archived(dir.path(), &mut rec).is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"precious\n");
        assert!(rec.archived.contains_key("../outside-sentinel"));
    }

    // 5c. Exact executable mask (0755 -> 0744) preserved across crash + slot collision.
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("run.sh"), b"orig-sh\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("run.sh", b"orig-sh\n", b"lab-sh\n")]);
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(src.join("run.sh"), exec.clone()).unwrap();
        let exp_sh = stage.expected.join("run.sh");
        std::fs::set_permissions(exp_sh, exec.clone()).unwrap();
        let lab_sh = stage.labeled.join("run.sh");
        std::fs::set_permissions(lab_sh, exec).unwrap();
        let stage_dir = stage.root.clone();
        std::mem::forget(stage);
        let run_path = src.join("run.sh");
        let mut rec = merging_record();
        let paths = [b"run.sh".as_slice()];
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with_swap_hook(
                move |pt| {
                    if pt == SwapPoint::BeforeMove(b"run.sh") {
                        let p = std::fs::Permissions::from_mode(0o744);
                        std::fs::set_permissions(&run_path, p).unwrap();
                    } else if pt == SwapPoint::AfterMove(b"run.sh") {
                        std::fs::write(&run_path, b"fresh\n").unwrap();
                        panic!("simulated stop after move-aside");
                    }
                },
                || {
                    let tmp_stage = LabelStage {
                        expected: stage_dir.join("expected"),
                        labeled: stage_dir.join("labeled"),
                        root: stage_dir.clone(),
                    };
                    let _ = swap(&src, dir.path(), &mut rec, &tmp_stage, &paths);
                    std::mem::forget(tmp_stage);
                },
            );
        }));
        clear_private_indexes(&git_dir);
        let saved = read_work(dir.path()).unwrap();
        let restoring = saved.merging.unwrap().restoring;
        let aside = Aside::new(&src, dir.path(), restoring).unwrap();
        let touched = BTreeSet::from([b"run.sh".to_vec()]);
        let err = aside
            .give_back(&touched, &mut BTreeSet::new())
            .unwrap_err()
            .to_string();
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"run.sh"));
        let want = held.display().to_string();
        assert!(err.contains(&want), "{err}");
        let mode = std::fs::metadata(&held).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o100);
        assert_eq!(std::fs::read(src.join("run.sh")).unwrap(), b"fresh\n");
    }

    // 5d. Inode-bound removal refuses to unlink a fresh regular file renamed over `held_a`
    // at `BeforeUnlink`, and `unlinkat` errors propagate while retaining `Merging.restoring`.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", b"orig-a\n", b"lab-a\n"),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let held_a = dir.path().join(aside::HELD).join(aside::name_of(b"a.txt"));
        let fresh = dir.path().join("fresh-replacement");
        let held_hook = held_a.clone();
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let res = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforeUnlink(b"a.txt") {
                    std::fs::write(&fresh, b"replacement-edit\n").unwrap();
                    std::fs::rename(&fresh, &held_hook).unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths),
        );
        assert!(res.is_err());
        assert_eq!(std::fs::read(&held_a).unwrap(), b"replacement-edit\n");
        let restoring = rec.merging.as_ref().unwrap().restoring.as_ref().unwrap();
        assert!(restoring.contains_key(&path_key(b"a.txt")));
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"orig-b\n");
    }

    // 6. Parent directory renamed to `saved` and replaced with a new `sub`: detected at
    // both `BeforeMove` and `BeforePlace`, preserving `saved/both.txt` and `sub/both.txt`.
    for at in [
        SwapPoint::BeforeMove(b"sub/both.txt"),
        SwapPoint::BeforePlace(b"sub/both.txt"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("sub/both.txt"), b"orig\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("sub/both.txt", b"orig\n", b"labeled\n")]);
        let src_move = src.clone();
        let mut rec = merging_record();
        let paths = [b"sub/both.txt".as_slice()];
        let res = run_with_swap_hook(
            move |pt| {
                if pt == at {
                    let from = src_move.join("sub");
                    let to = src_move.join("saved");
                    std::fs::rename(&from, &to).unwrap();
                    std::fs::create_dir(&from).unwrap();
                    std::fs::write(from.join("both.txt"), b"edited-new\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap(),
        );
        assert_eq!(res, Labeled::Changed("sub/both.txt".into()));
        let saved = std::fs::read(src.join("saved/both.txt")).unwrap();
        assert_eq!(saved, b"orig\n");
        let current = std::fs::read(src.join("sub/both.txt")).unwrap();
        assert_eq!(current, b"edited-new\n");
    }
}

/// hgl-ai#5681: a concurrent edit to a conflicted file between `git merge` and separator
/// labeling is never overwritten and is preserved by selective undo and later `drop_merge`.
#[cfg(feature = "integration")]
#[test]
fn a_concurrent_edit_to_a_conflicted_file_is_not_overwritten_when_labeling() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Concurrent edit injected before `checkout-index`, at `write-tree` (after building
    // the labeled tree), and at `ls-tree` (right after `git merge`), both resolved and edited
    // while keeping markers.
    for (hook, edit) in [
        ("checkout-index", "printf 'mine\\n' > 'FILE'\n"),
        ("write-tree", "printf 'mine\\n' > 'FILE'\n"),
        ("ls-tree", "printf 'mine\\n' > 'FILE'\n"),
        (
            "ls-tree",
            "printf 'note\\n' > 'FILE.tmp' && cat 'FILE' >> 'FILE.tmp' && mv 'FILE.tmp' 'FILE'\n",
        ),
    ] {
        let e = env();
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        let script = edit.replace("FILE", &target.display().to_string());
        e.at(hook, &script);
        let err = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap_err()
            .to_string();
        let end = "it was not undone: both.txt";
        assert!(err.ends_with(end), "{hook}: {err}");
        assert!(e.root.join(format!("at-{hook}.run")).exists());
        let saved = std::fs::read_to_string(&target).unwrap();
        if edit.contains("mine") {
            assert_eq!(saved, "mine\n", "{hook}");
        } else {
            assert!(saved.starts_with("note\n"), "{hook}: {saved}");
            let sep = format!("======= {base}");
            assert!(!saved.contains(&sep), "{hook}: {saved}");
        }
        assert!(e.record().merging.is_some());
        // Recovery drop_merge refuses to overwrite the concurrent edit too.
        let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(why.ends_with(end), "{hook}: {why}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), saved);
    }

    // 2. Two conflicted files: editing `b.txt` preserves it even after `a.txt` is labeled.
    {
        let e = env();
        commit(&e.git, &e.src(), "a.txt", "ours-a\n", "ours a");
        commit(&e.git, &e.src(), "b.txt", "ours-b\n", "ours b");
        commit(&e.git, &e.seed, "a.txt", "theirs-a\n", "theirs a");
        commit(&e.git, &e.seed, "b.txt", "theirs-b\n", "theirs b");
        let base = e.land(&[]);
        let b_path = e.src().join("b.txt");
        e.at(
            "write-tree",
            &format!("printf 'mine-b\\n' > '{}'\n", b_path.display()),
        );
        let err = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("it was not undone: b.txt"), "{err}");
        assert_eq!(std::fs::read_to_string(&b_path).unwrap(), "mine-b\n");
    }

    // 3. Smudge/clean filter: concurrent edit is detected and preserved too.
    {
        let e = env();
        for (name, tr) in [("smudge", "tr '<>' '()'"), ("clean", "tr '()' '<>'")] {
            let name = format!("filter.signs.{name}");
            e.git.run(&e.src(), ["config", &name, tr]).unwrap();
        }
        commit(
            &e.git,
            &e.src(),
            ".gitattributes",
            "both.txt filter=signs conflict-marker-size=10\n",
            "attributes",
        );
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        e.at(
            "checkout-index",
            &format!("printf 'mine-filtered\\n' > '{}'\n", target.display()),
        );
        let err = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("it was not undone: both.txt"), "{err}");
        let got = std::fs::read_to_string(&target).unwrap();
        assert_eq!(got, "mine-filtered\n");
    }

    // 4. CRLF conversion on `text eol=lf`: detected and preserved through undo and drop_merge
    // even though `git add` would normalize CRLF back to AUTO_MERGE.
    {
        let e = env();
        commit(
            &e.git,
            &e.src(),
            ".gitattributes",
            "both.txt text eol=lf\n",
            "attributes",
        );
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        e.at(
            "checkout-index",
            &format!(
                "awk '{{printf \"%s\\r\\n\", $0}}' '{p}' > '{p}.crlf' && mv '{p}.crlf' '{p}'\n",
                p = target.display()
            ),
        );
        let err = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap_err()
            .to_string();
        let end = "it was not undone: both.txt";
        assert!(err.ends_with(end), "{err}");
        let bytes = std::fs::read(&target).unwrap();
        assert!(bytes.windows(2).any(|w| w == b"\r\n"));
        let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(why.ends_with(end), "{why}");
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
        // Restoring exact HEAD bytes and mode lets subsequent drop_merge undo cleanly.
        std::fs::write(&target, b"ours\n").unwrap();
        e.trees.drop_merge(&e.dir).unwrap();
        assert_eq!(e.record().merging, None);
        assert!(!e.git_dir().join("MERGE_HEAD").exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"ours\n");
    }

    // 5. `chmod +x` on a 100644 conflicted file is detected and preserved through undo and
    // subsequent `drop_merge`, while restoring exact HEAD bytes and mode allows clean undo.
    {
        let e = env();
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        e.at(
            "checkout-index",
            &format!("chmod +x '{}'\n", target.display()),
        );
        let err = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap_err()
            .to_string();
        let end = "it was not undone: both.txt";
        assert!(err.ends_with(end), "{err}");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0);
        let why = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(why.ends_with(end), "{why}");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0);
        // Restoring exact HEAD bytes and 0644 mode allows drop_merge to undo cleanly.
        std::fs::write(&target, b"ours\n").unwrap();
        let plain = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(&target, plain).unwrap();
        e.trees.drop_merge(&e.dir).unwrap();
        assert_eq!(e.record().merging, None);
    }

    // 6. Concurrent revert to exact HEAD bytes at `write-tree` cleanly undoes the merge,
    // while CRLF of HEAD (`ours\r\n` on `text eol=lf`) is preserved.
    {
        let e = env();
        commit(
            &e.git,
            &e.src(),
            ".gitattributes",
            "both.txt text eol=lf\n",
            "attributes",
        );
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        e.at(
            "write-tree",
            &format!("printf 'ours\\n' > '{}'\n", target.display()),
        );
        let merged = e.trees.merge_main(&e.dir, &base, MergeFor::SentBack);
        let merged = merged.unwrap();
        assert!(
            matches!(&merged, Merged::No(why) if why.contains("both.txt")),
            "{merged:?}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"ours\n");
        assert_eq!(e.record().merging, None);
        assert!(!e.git_dir().join("MERGE_HEAD").exists());

        e.at(
            "write-tree",
            &format!("printf 'ours\\r\\n' > '{}'\n", target.display()),
        );
        let err = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("it was not undone: both.txt"), "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"ours\r\n");
    }

    // 7. Interrupted labeling with CRLF edit (either in the held copy or recreated in the
    // checkout slot while the held copy stays untouched) is preserved across uninterrupted
    // recovery and a crash between `give_back` and `write_work`.
    for mode in [0u8, 1, 2] {
        let e = env();
        commit(
            &e.git,
            &e.src(),
            ".gitattributes",
            "both.txt text eol=lf\n",
            "attributes",
        );
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        let target_hook = target.clone();
        let held_copy = e.dir.join(aside::HELD).join(aside::name_of(b"both.txt"));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with_swap_hook(
                move |pt| {
                    if mode != 2 && pt == SwapPoint::BeforeMove(b"both.txt") {
                        let text = std::fs::read_to_string(&target_hook).unwrap();
                        let crlf = text.replace('\n', "\r\n");
                        std::fs::write(&target_hook, crlf).unwrap();
                    } else if pt == SwapPoint::AfterMove(b"both.txt") {
                        if mode == 2 {
                            let text = std::fs::read_to_string(&held_copy).unwrap();
                            let crlf = text.replace('\n', "\r\n");
                            std::fs::write(&target_hook, crlf).unwrap();
                        }
                        panic!("simulated stop after move-aside");
                    }
                },
                || {
                    let _ = e.trees.merge_main(&e.dir, &base, MergeFor::SentBack);
                },
            );
        }));
        if mode == 1 {
            // Simulate stopping after `give_back` unlinked `undo` and before `write_work`.
            let restoring = e.record().merging.unwrap().restoring;
            let src = e.src();
            let aside = Aside::new(&src, &e.dir, restoring).unwrap();
            let touched = BTreeSet::from([b"both.txt".to_vec()]);
            aside.give_back(&touched, &mut BTreeSet::new()).unwrap();
            assert!(!e.dir.join(aside::HELD).exists());
            let m = e.record().merging.unwrap();
            assert!(m.restoring.is_some() && m.dirty.is_empty());
        }
        let end = "it was not undone: both.txt";
        let err1 = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(err1.ends_with(end), "mode {mode}: {err1}");
        let bytes = std::fs::read(&target).unwrap();
        assert!(bytes.windows(2).any(|w| w == b"\r\n"), "mode {mode}");
        let err2 = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(err2.ends_with(end), "mode {mode}: {err2}");
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
        // Restoring exact HEAD allows clean recovery.
        std::fs::write(&target, b"ours\n").unwrap();
        e.trees.drop_merge(&e.dir).unwrap();
        assert_eq!(e.record().merging, None);
    }

    // 8. Exact HEAD recovery renders HEAD with HEAD's own `.gitattributes`, not the
    // checkout's merged `.gitattributes` (HEAD `text eol=lf`, main `text eol=crlf`).
    {
        let e = env();
        commit(
            &e.git,
            &e.seed,
            ".gitattributes",
            "both.txt text eol=lf\n",
            "base attributes",
        );
        let base0 = e.land(&[]);
        let fetch = ["fetch", "--quiet", "origin", "main"];
        e.git.run(&e.src(), fetch).unwrap();
        let ff = ["merge", "--ff-only", &base0];
        e.git.run(&e.src(), ff).unwrap();
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(
            &e.git,
            &e.seed,
            ".gitattributes",
            "both.txt text eol=crlf\n",
            "main attributes",
        );
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        e.at(
            "write-tree",
            &format!("printf 'ours\\r\\n' > '{}'\n", target.display()),
        );
        let err = e
            .trees
            .merge_main(&e.dir, &base, MergeFor::SentBack)
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("it was not undone: both.txt"), "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"ours\r\n");
        // Restoring exact pre-merge HEAD LF bytes succeeds despite checkout's `eol=crlf`.
        std::fs::write(&target, b"ours\n").unwrap();
        e.trees.drop_merge(&e.dir).unwrap();
        assert_eq!(e.record().merging, None);
        assert_eq!(std::fs::read(&target).unwrap(), b"ours\n");
    }

    // 9. Active writer held open across both labeling refusal and `drop_merge` recovery:
    // neither labeling nor `Aside::give_back` unlinks `<dir>/undo/<name>` while the writer
    // stays open, so writes made after `drop_merge` still land on disk.
    #[cfg(target_os = "linux")]
    {
        use std::io::{Seek as _, Write as _};
        let e = env();
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        let holder = Arc::new(std::sync::Mutex::new(None::<std::fs::File>));
        let holder_hook = Arc::clone(&holder);
        let target_hook = target.clone();
        let err = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforeMove(b"both.txt") {
                    let f = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&target_hook)
                        .unwrap();
                    *holder_hook.lock().unwrap() = Some(f);
                }
            },
            || {
                e.trees
                    .merge_main(&e.dir, &base, MergeFor::SentBack)
                    .unwrap_err()
                    .to_string()
            },
        );
        let held = e.dir.join(aside::HELD).join(aside::name_of(b"both.txt"));
        let want = held.display().to_string();
        assert!(err.contains(&want), "{err}");
        // Run `drop_merge` BEFORE the open writer writes: `give_back` must still keep `held`.
        let err_rec = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(err_rec.contains(&want), "{err_rec}");
        assert!(held.exists());
        let mut writer = holder.lock().unwrap().take().unwrap();
        writer.set_len(0).unwrap();
        writer.seek(std::io::SeekFrom::Start(0)).unwrap();
        writer.write_all(b"after-drop-merge\n").unwrap();
        writer.flush().unwrap();
        drop(writer);
        assert_eq!(std::fs::read(&held).unwrap(), b"after-drop-merge\n");
        let err_after = e.trees.drop_merge(&e.dir).unwrap_err().to_string();
        assert!(err_after.contains(&want), "{err_after}");
        assert_eq!(std::fs::read(&held).unwrap(), b"after-drop-merge\n");
    }

    // 10. Non-lease fallback end-to-end through `merge_main` and `drop_merge`:
    // Clean undo retains archives and still reconciles interrupted duplicate links.
    #[cfg(target_os = "linux")]
    {
        use std::io::{Seek as _, Write as _};
        // (a) Clean undo retains every archived original.
        let e = env();
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let merged = aside::run_without_lease(|| {
            e.trees
                .merge_main(&e.dir, &base, MergeFor::SentBack)
                .unwrap()
        });
        assert_eq!(merged, Merged::Yes);
        let archived = e.record().archived;
        assert!(!archived.is_empty());
        aside::run_without_lease(|| e.trees.drop_merge(&e.dir).unwrap());
        assert_eq!(e.record().merging, None);
        for (name, entry) in archived {
            assert_eq!(e.record().archived.get(&name), Some(&entry));
            assert!(e.dir.join(aside::ARCHIVES).join(name).is_file());
        }

        // (b) Recover an interrupted archive from the old layout. Moving its archive
        // name to scratch preserves the inode and lets recovery retire the duplicate.
        let e = env();
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let merged = aside::run_without_lease(|| {
            e.trees
                .merge_main(&e.dir, &base, MergeFor::SentBack)
                .unwrap()
        });
        assert_eq!(merged, Merged::Yes);
        let mut rec = e.record();
        let (arch_name, arch_entry) = rec.archived.iter().next().unwrap();
        let arch_path = e.dir.join(aside::ARCHIVES).join(arch_name);
        let undo = e.dir.join(aside::HELD);
        std::fs::create_dir(&undo).unwrap();
        let legacy_archive = undo.join(arch_name);
        std::fs::rename(&arch_path, &legacy_archive).unwrap();
        let held_path = undo.join(aside::name_of(b"both.txt"));
        std::fs::hard_link(&legacy_archive, &held_path).unwrap();
        let mut restoring = Prints::new();
        restoring.insert(path_key(b"both.txt"), arch_entry.print.clone());
        rec.merging.as_mut().unwrap().restoring = Some(restoring);
        write_work(&e.dir, &rec).unwrap();
        aside::run_without_lease(|| e.trees.drop_merge(&e.dir).unwrap());
        assert_eq!(e.record().merging, None);
        assert!(e.record().archived.contains_key(arch_name));
        assert!(arch_path.is_file());
        assert!(!undo.exists());

        // (c) An original open across recovery remains reachable for a later write.
        let e = env();
        commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
        commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
        let base = e.land(&[]);
        let target = e.src().join("both.txt");
        let holder = Arc::new(std::sync::Mutex::new(None::<std::fs::File>));
        let holder_hook = Arc::clone(&holder);
        let target_hook = target.clone();
        let merged = aside::run_without_lease(|| {
            run_with_swap_hook(
                move |pt| {
                    if pt == SwapPoint::BeforeMove(b"both.txt") {
                        let f = std::fs::OpenOptions::new()
                            .write(true)
                            .open(&target_hook)
                            .unwrap();
                        *holder_hook.lock().unwrap() = Some(f);
                    }
                },
                || {
                    e.trees
                        .merge_main(&e.dir, &base, MergeFor::SentBack)
                        .unwrap()
                },
            )
        });
        assert_eq!(merged, Merged::Yes);
        let archived = e.record().archived;
        assert_eq!(archived.len(), 1);
        let (arch_name, _) = archived.iter().next().unwrap();
        let arch_path = e.dir.join(aside::ARCHIVES).join(arch_name);
        let mut writer = holder.lock().unwrap().take().unwrap();
        aside::run_without_lease(|| e.trees.drop_merge(&e.dir).unwrap());
        assert!(e.record().archived.contains_key(arch_name));
        writer.set_len(0).unwrap();
        writer.seek(std::io::SeekFrom::Start(0)).unwrap();
        writer.write_all(b"late-fallback-edit\n").unwrap();
        writer.flush().unwrap();
        drop(writer);
        assert_eq!(std::fs::read(&arch_path).unwrap(), b"late-fallback-edit\n");
        // A fresh commit checks the archive before moving HEAD or owing a commit.
        let head_before = e.head();
        std::fs::write(&target, b"resolved\n").unwrap();
        let err = aside::run_without_lease(|| e.turn_end().unwrap_err());
        let msg = format!("{err:?}");
        assert!(msg.contains(&arch_path.display().to_string()), "{msg}");
        assert_eq!(e.head(), head_before);
        let after = e.record();
        assert!(after.committing.is_none() && after.pending.is_none());
        assert!(after.archived.contains_key(arch_name));
    }
}

#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn a_journaled_commit_retry_stops_if_a_retained_conflict_original_changed() {
    let e = env();
    commit(&e.git, &e.src(), "both.txt", "ours\n", "ours");
    commit(&e.git, &e.seed, "both.txt", "theirs\n", "theirs");
    let base = e.land(&[]);
    aside::run_without_lease(|| {
        assert_eq!(
            e.trees
                .merge_main(&e.dir, &base, MergeFor::SentBack)
                .unwrap(),
            Merged::Yes
        );
        e.write("both.txt", "my resolution of the conflicting versions\n");
        let parent = e.head();
        e.stopped_at(Until::Journal);
        let before = e.record();
        assert!(before.committing.is_some());
        assert_eq!(e.head(), parent);
        let name = before.archived.keys().next().unwrap();
        let archive = e.dir.join(aside::ARCHIVES).join(name);
        std::fs::write(&archive, b"late edit to the original\n").unwrap();

        let err = e
            .trees
            .work_turn_end(&e.dir, &e.file, &rules())
            .now()
            .unwrap_err()
            .to_string();
        assert!(err.contains("modified archived originals"), "{err}");
        assert!(err.contains(&archive.display().to_string()), "{err}");
        assert_eq!(e.head(), parent);
        let after = e.record();
        assert_eq!(after.committing, before.committing);
        assert_eq!(after.pending, before.pending);
        assert_eq!(after.archived, before.archived);
        assert_eq!(
            std::fs::read(&archive).unwrap(),
            b"late edit to the original\n"
        );
    });
}
