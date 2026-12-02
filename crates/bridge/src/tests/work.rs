//! hgl-ai#498: with `[bridge] work = "assist"` the bridge commits and pushes what a turn
//! leaves, adopts what an old-skill turn did itself, and a restart between its commit and
//! its push pushes once. Pushes are counted by a `git` wrapper the bridge runs.

use super::*;

/// The harness in assist mode, its bridge's git counting pushes (and failing them while
/// `<root>/push-off` exists) and committing as a bot identity.
fn assist() -> H {
    let mut h = harness();
    h.cfg.bridge.work = hgl_ai_config::WorkMode::Assist;
    let wrapper = h.root.join("git-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
for a in "$@"; do
  if [ "$a" = push ]; then
    if [ -f '{root}/push-off' ]; then echo push-failed >> '{root}/pushes'; echo 'fatal: unable to access origin' >&2; exit 128; fi
    echo push >> '{root}/pushes'; break
  fi
done
exec git "$@"
"#,
            root = h.root.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    h.git.program = wrapper;
    for (k, v) in [
        ("GIT_AUTHOR_NAME", "bot"),
        ("GIT_AUTHOR_EMAIL", "bot@example.invalid"),
        ("GIT_COMMITTER_NAME", "bot"),
        ("GIT_COMMITTER_EMAIL", "bot@example.invalid"),
    ] {
        h.git.env.push((k.into(), v.into()));
    }
    h
}

fn pushes(h: &H) -> Vec<String> {
    std::fs::read_to_string(h.root.join("pushes"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

fn rev(h: &H, at: &Path, rev: &str) -> String {
    h.git
        .run(at, ["rev-parse", rev])
        .unwrap()
        .trim()
        .to_string()
}

fn origin(h: &H, branch: &str) -> Option<String> {
    h.git
        .run(
            &h.seed,
            ["ls-remote", "origin", &format!("refs/heads/{branch}")],
        )
        .unwrap()
        .split_whitespace()
        .next()
        .map(str::to_string)
}

/// The agent writes `$file` in its checkout, then ends cleanly.
fn writes(h: &H, file: &str) {
    h.script(
        "codex",
        &format!(
            "echo '{file}' > '{file}'\ncat '{}'",
            fixture("codex-ok.jsonl")
        ),
    );
}

async fn turn(h: &H, kind: Kind) {
    let mut n = note(kind, "w1", 55, &format!("[claude] {kind}: demo#55"));
    n.class = Some(TaskClass::Simple);
    let s = h.bus.push("w1", n);
    eventually("the note is acked", || h.bus.events(s) == [Ev::Ack]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assist_mode_commits_and_pushes_what_a_turn_leaves() {
    let h = assist();
    writes(&h, "left.txt");
    let (tx, j) = h.start(&["w1"]);
    turn(&h, Kind::Assign).await;
    let dir = h.work().join("w1/demo-55");
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
    let head = rev(&h, &src, "HEAD");
    assert_eq!(origin(&h, &branch).as_deref(), Some(head.as_str()));
    assert_eq!(pushes(&h), ["push"]);
    let msg = h.git.run(&src, ["log", "-1", "--format=%B"]).unwrap();
    assert!(msg.starts_with("wip: demo#55 turn end (w1)\n"), "{msg}");
    assert!(msg.contains("\nHgl-Ai-Seat: w1\n"), "{msg}");
    assert!(msg.contains("\nHgl-Ai-Task: demo#55\n"), "{msg}");
    let prompt = h.calls("codex").swap_remove(0).stdin;
    assert!(
        prompt.contains("hgl-ai work checkpoint --message-file F"),
        "{prompt}"
    );

    // An old-skill turn commits and pushes itself: adopted, nothing pushed again.
    h.script(
        "codex",
        &format!(
            "echo own > own.txt && git add own.txt && git -c user.name=a -c user.email=a@example.invalid commit -qm own && git push -q origin HEAD:{branch}\ncat '{}'",
            fixture("codex-ok.jsonl")
        ),
    );
    turn(&h, Kind::Sendback).await;
    let own = rev(&h, &src, "HEAD");
    assert_ne!(own, head);
    assert_eq!(origin(&h, &branch).as_deref(), Some(own.as_str()));
    assert_eq!(pushes(&h), ["push"], "no second push (#399)");
    stop(tx, j).await;
}

/// PC-10: a commit whose push did not happen is pushed once by the restarted bridge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_bridge_pushes_the_owed_commit_once() {
    let h = assist();
    writes(&h, "left.txt");
    std::fs::write(h.root.join("push-off"), "").unwrap();
    let (tx, j) = h.start(&["w1"]);
    turn(&h, Kind::Assign).await;
    let dir = h.work().join("w1/demo-55");
    let src = dir.join("src");
    let branch = hgl_ai_tree::read_task(&dir).unwrap().branch.unwrap();
    let made = rev(&h, &src, "HEAD");
    let rec = hgl_ai_tree::work::read_work(&dir).unwrap();
    assert_eq!(rec.pending.as_deref(), Some(made.as_str()));
    assert!(rec.held.as_deref().unwrap().contains(&made), "{rec:?}");
    assert_eq!(origin(&h, &branch), None);
    stop(tx, j).await;

    // A new bridge: the next turn opens with what was held, adds nothing, pushes once.
    std::fs::remove_file(h.root.join("push-off")).unwrap();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    turn(&h, Kind::Sendback).await;
    let prompt = h.calls("codex").pop().unwrap().stdin;
    assert!(
        prompt.contains("left this tree as it was: push refused"),
        "{prompt}"
    );
    assert_eq!(rev(&h, &src, "HEAD"), made);
    assert_eq!(origin(&h, &branch).as_deref(), Some(made.as_str()));
    assert_eq!(pushes(&h), ["push-failed", "push"]);
    turn(&h, Kind::Sendback).await;
    assert_eq!(pushes(&h), ["push-failed", "push"], "no duplicate push");
    let rec = hgl_ai_tree::work::read_work(&dir).unwrap();
    assert_eq!((rec.pending, rec.held), (None, None));
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_mode_leaves_the_branch_to_the_agent() {
    let mut h = assist();
    h.cfg.bridge.work = hgl_ai_config::WorkMode::Agent;
    writes(&h, "left.txt");
    let (tx, j) = h.start(&["w1"]);
    turn(&h, Kind::Assign).await;
    let dir = h.work().join("w1/demo-55");
    let status = h
        .git
        .run(&dir.join("src"), ["status", "--porcelain"])
        .unwrap();
    assert_eq!(status, "?? left.txt\n");
    assert!(pushes(&h).is_empty());
    assert!(!dir.join(hgl_ai_tree::work::WORK_FILE).exists());
    assert!(!h.calls("codex")[0].stdin.contains("work checkpoint"));
    stop(tx, j).await;
}
