//! Worktree checks for stamping a role's outgoing notes.

use hgl_ai_proto::redact::single_line;
use hgl_ai_tree::TaskFile;

use crate::note_send::TurnContext;
use hgl_ai_bridge::note_send::refusal;

/// Result of checking whether a task tree is clean at its branch's pushed head (hgl-ai#1945).
/// Distinct from operational `git`/`ls-remote` failures, which return `Err` and are never
/// silently treated as `NotPushed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PushState {
    Pushed(String),
    NotPushed,
}

impl TurnContext {
    /// The tree's `HEAD`: the implementor's head for every note of the turn.
    pub(crate) async fn tree_head(&self) -> Result<String, String> {
        let out = self
            .git_run(vec!["rev-parse".into(), "HEAD".into()])
            .await?;
        let head = out.trim().to_string();
        if !hgl_ai_proto::turns::is_head(&head) {
            return Err(refusal(format!(
                "the task tree's HEAD is not a full commit id: {}",
                single_line(&head, 80)
            )));
        }
        Ok(head)
    }

    /// Classify the task tree for turn-end Ready recovery: `Ok(Pushed(head))` when clean
    /// and matching `origin/<branch>`, `Ok(NotPushed)` when dirty, branchless, unpushed or
    /// diverged, and `Err` on operational `git`/`ls-remote` failures so they are never
    /// dropped silently (hgl-ai#1945).
    pub(crate) async fn check_push_state(&self, task: &TaskFile) -> Result<PushState, String> {
        let status = self
            .git_run(vec!["status".into(), "--porcelain".into()])
            .await
            .map_err(|e| format!("cannot read the task tree: {e}"))?;
        if status.lines().any(|line| !line.is_empty()) {
            return Ok(PushState::NotPushed);
        }
        let Some(branch) = task.branch.as_deref().filter(|branch| !branch.is_empty()) else {
            return Ok(PushState::NotPushed);
        };
        let head = self.tree_head().await?;
        let refname = format!("refs/heads/{branch}");
        let listed = self
            .git_run(vec!["ls-remote".into(), "origin".into(), refname.clone()])
            .await
            .map_err(|e| format!("cannot read the pushed head of {branch}: {e}"))?;
        let pushed = listed.lines().find_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            (name == refname && hgl_ai_proto::turns::is_head(sha)).then(|| sha.to_string())
        });
        match pushed {
            Some(pushed) if pushed == head => Ok(PushState::Pushed(head)),
            _ => Ok(PushState::NotPushed),
        }
    }

    /// A Ready is only sent from a clean tree at the branch's pushed head (hgl-ai#475):
    /// the bridge names both commits when they differ.
    ///
    /// The head is checked against the branch the tree is on: a task with several open
    /// PRs switches branches in its one tree, and the registered branch stays the first
    /// one until a turn boundary adopts another (hgl-ai#2598). Another branch must be
    /// named for the task; a detached checkout keeps the registered branch.
    pub(crate) async fn check_ready(&self, task: &TaskFile, head: &str) -> Result<(), String> {
        require_pushed(task, &self.branch_prefix, head, |args| self.git_bytes(args)).await
    }

    /// Git's stdout unchanged: the Ready check compares ref names byte for byte.
    async fn git_bytes(&self, args: Vec<String>) -> Result<Vec<u8>, String> {
        let git = self.git.clone();
        let cwd = self.checkout.clone();
        let joined = args.join(" ");
        tokio::task::spawn_blocking(move || git.run_bytes_env(&cwd, args, &[]))
            .await
            .map_err(|e| refusal(format!("git {joined}: {e}")))?
            .map_err(|e| refusal(format!("git {joined}: {e}")))
    }

    async fn git_run(&self, args: Vec<String>) -> Result<String, String> {
        let git = self.git.clone();
        let cwd = self.checkout.clone();
        let joined = args.join(" ");
        let out = tokio::task::spawn_blocking(move || git.run(&cwd, args))
            .await
            .map_err(|e| refusal(format!("git {joined}: {e}")))?
            .map_err(|e| refusal(format!("git {joined}: {e}")))?;
        Ok(out)
    }
}

/// What a tree is on: its `HEAD` and the branch it names (`None`: detached).
#[derive(Debug, PartialEq, Eq)]
struct Position {
    head: String,
    branch: Option<String>,
}

/// One line of git's output: only the line ending is removed, and the text must be valid
/// UTF-8, so a name is never trimmed or repaired into another ref's name (hgl-ai#2598).
fn one_line(what: &str, out: Vec<u8>) -> Result<String, String> {
    let mut out = out;
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    String::from_utf8(out).map_err(|_| {
        refusal(format!(
            "Ready refused: the tree's {what} is not valid UTF-8"
        ))
    })
}

/// Read `HEAD` and the full ref it names, so a same-named tag cannot change the branch and
/// only a detached `HEAD` is branchless; any other failure refuses (hgl-ai#2598).
async fn position<F: Future<Output = Result<Vec<u8>, String>> + Send>(
    git: &impl Fn(Vec<String>) -> F,
) -> Result<Position, String> {
    let read = |what: &str, out: Result<Vec<u8>, String>| {
        out.map_err(|e| refusal(format!("Ready refused: cannot read the tree's {what}: {e}")))
            .and_then(|out| one_line(what, out))
    };
    let head = read("HEAD", git(vec!["rev-parse".into(), "HEAD".into()]).await)?;
    if !hgl_ai_proto::turns::is_head(&head) {
        return Err(refusal(format!(
            "Ready refused: the task tree's HEAD is not a full commit id: {}",
            single_line(&head, 80)
        )));
    }
    let named = read(
        "branch",
        git(vec![
            "rev-parse".into(),
            "--symbolic-full-name".into(),
            "HEAD".into(),
        ])
        .await,
    )?;
    let branch = if named == "HEAD" {
        None
    } else if let Some(branch) = named.strip_prefix("refs/heads/") {
        Some(branch.to_string())
    } else {
        return Err(refusal(format!(
            "Ready refused: the task tree's HEAD names {}, not a branch",
            single_line(&named, 80)
        )));
    };
    Ok(Position { head, branch })
}

/// The remote branch a Ready's head is checked against: the registered branch for a
/// detached checkout or the task's own (possibly aliased) local branch, else the checked-out
/// branch, which must be named for the task.
fn ready_target(
    task: &TaskFile,
    prefix: &str,
    checked_out: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(name) = checked_out else {
        return Ok(task.branch.clone());
    };
    if task.local() == Some(name) {
        return Ok(task.branch.clone());
    }
    let named = hgl_ai_proto::check_branch(name).is_ok()
        && hgl_ai_tree::slug::branch_starts(prefix, task.issue)
            .iter()
            .any(|start| name.starts_with(start));
    if named {
        return Ok(Some(name.to_string()));
    }
    Err(refusal(format!(
        "Ready refused: the checkout is on {}, which is not the task's registered branch or \
         named for task #{}; switch to a task branch or register it with `hgl-ai tree \
         set-branch`",
        single_line(name, 80),
        task.issue
    )))
}

async fn require_pushed<F: Future<Output = Result<Vec<u8>, String>> + Send>(
    task: &TaskFile,
    prefix: &str,
    head: &str,
    git: impl Fn(Vec<String>) -> F,
) -> Result<(), String> {
    let before = position(&git).await?;
    if before.head != head {
        return Err(refusal(format!(
            "Ready refused: tree HEAD moved from {head} to {} during the check; retry",
            before.head
        )));
    }
    let status = git(vec!["status".into(), "--porcelain".into()])
        .await
        .map_err(|e| refusal(format!("Ready refused: cannot read the task tree: {e}")))?;
    let changed = status
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .count();
    if changed > 0 {
        return Err(refusal(format!(
            "Ready refused: the task tree has {changed} uncommitted change(s); commit and \
                 push them first"
        )));
    }
    let target = ready_target(task, prefix, before.branch.as_deref())?;
    let Some(branch) = target.as_deref().filter(|branch| !branch.is_empty()) else {
        return Err(refusal(format!(
            "Ready refused: the task's branch is unknown, so tree HEAD {head} cannot be \
                 checked against origin"
        )));
    };
    let refname = format!("refs/heads/{branch}");
    let listed = git(vec!["ls-remote".into(), "origin".into(), refname.clone()])
        .await
        .map_err(|e| {
            refusal(format!(
                "Ready refused: cannot read the pushed head of {branch}: {e}"
            ))
        })?;
    // The branch and HEAD checked must still be the ones the Ready reports.
    if position(&git).await? != before {
        return Err(refusal(
            "Ready refused: the checkout changed branch or HEAD during the check; retry",
        ));
    }
    let pushed = listed.split(|byte| *byte == b'\n').find_map(|line| {
        let tab = line.iter().position(|byte| *byte == b'\t')?;
        let (sha, name) = (std::str::from_utf8(&line[..tab]).ok()?, &line[tab + 1..]);
        (name == refname.as_bytes() && hgl_ai_proto::turns::is_head(sha)).then(|| sha.to_string())
    });
    match pushed {
        Some(pushed) if pushed == head => Ok(()),
        Some(pushed) => Err(refusal(format!(
            "Ready refused: tree HEAD {head} is not the pushed head {pushed} of {branch}; \
                 push it first"
        ))),
        None => Err(refusal(format!(
            "Ready refused: branch {branch} has no pushed head (tree HEAD {head}); push it \
                 first"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Ready, ready};
    use std::sync::Mutex;

    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn task(branch: &str, local: Option<&str>) -> TaskFile {
        serde_json::from_value(serde_json::json!({
            "seat": "w1", "repo": "demo", "issue": 1, "review": false,
            "head": null, "branch": branch, "local_branch": local,
            "base": "origin/main", "main": HEAD, "start": HEAD,
            "created_at": "20261203T000000Z", "families": [],
        }))
        .unwrap()
    }

    /// Scripted `git`: each read answers its next scripted reply and repeats the last.
    /// Replies are raw bytes with git's line ending, as the real command prints them.
    struct Script {
        heads: Vec<&'static str>,
        names: Vec<Result<Vec<u8>, &'static str>>,
        remote: String,
        dirty: bool,
        reads: Mutex<(usize, usize)>,
        asked: Mutex<Vec<Vec<String>>>,
    }

    impl Script {
        fn on(branch: &'static str, remote: String) -> Self {
            Script {
                heads: vec![HEAD],
                names: vec![Ok(branch.as_bytes().to_vec())],
                remote,
                dirty: false,
                reads: Mutex::default(),
                asked: Mutex::default(),
            }
        }

        fn raw(branch: &[u8], remote: String) -> Self {
            let mut script = Script::on("", remote);
            script.names = vec![Ok(branch.to_vec())];
            script
        }

        fn git(&self, args: Vec<String>) -> Ready<Result<Vec<u8>, String>> {
            self.asked.lock().unwrap().push(args.clone());
            let mut reads = self.reads.lock().unwrap();
            let out = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
                ["rev-parse", "HEAD"] => {
                    let head = self.heads[reads.0.min(self.heads.len() - 1)];
                    reads.0 += 1;
                    Ok(format!("{head}\n").into_bytes())
                }
                ["rev-parse", "--symbolic-full-name", "HEAD"] => {
                    let name = &self.names[reads.1.min(self.names.len() - 1)];
                    reads.1 += 1;
                    name.clone()
                        .map(|mut name| {
                            name.push(b'\n');
                            name
                        })
                        .map_err(String::from)
                }
                ["status", "--porcelain"] => Ok(if self.dirty { " M f\n" } else { "" }.into()),
                // `ls-remote` lists only the ref asked for.
                ["ls-remote", "origin", asked] => Ok(self
                    .remote
                    .lines()
                    .filter(|line| line.split_once('\t').is_some_and(|(_, name)| name == asked))
                    .map(|line| format!("{line}\n"))
                    .collect::<String>()
                    .into_bytes()),
                _ => panic!("unexpected git {args:?}"),
            };
            ready(out)
        }

        async fn check(&self, task: &TaskFile, head: &str) -> Result<(), String> {
            require_pushed(task, "", head, |args| self.git(args)).await
        }

        fn listed(&self, refname: &str) -> bool {
            self.asked
                .lock()
                .unwrap()
                .iter()
                .any(|args| args == &["ls-remote", "origin", refname])
        }

        fn listed_any(&self) -> bool {
            self.asked
                .lock()
                .unwrap()
                .iter()
                .any(|args| args[0] == "ls-remote")
        }
    }

    #[tokio::test]
    async fn ready_requires_a_clean_tree_and_its_exact_pushed_branch() {
        for (dirty, remote, allowed) in [
            (false, format!("{HEAD}\trefs/heads/q1-topic"), true),
            (false, format!("{HEAD}\trefs/heads/other"), false),
            (false, format!("{OTHER}\trefs/heads/q1-topic"), false),
            (false, String::new(), false),
            (true, String::new(), false),
        ] {
            let mut script = Script::on("refs/heads/q1-topic", remote);
            script.dirty = dirty;
            let result = script.check(&task("q1-topic", None), HEAD).await;
            assert_eq!(result.is_ok(), allowed, "{result:?}");
        }
    }

    #[tokio::test]
    async fn a_second_task_branch_is_checked_against_its_own_pushed_head() {
        let registered = task("q1-first", None);
        let pushed = Script::on(
            "refs/heads/q1-second",
            format!("{HEAD}\trefs/heads/q1-second"),
        );
        pushed.check(&registered, HEAD).await.unwrap();
        assert!(pushed.listed("refs/heads/q1-second"));
        assert!(!pushed.listed("refs/heads/q1-first"));
        // Stale and unpushed heads of the second branch are refused, naming it.
        let stale = Script::on(
            "refs/heads/q1-second",
            format!("{OTHER}\trefs/heads/q1-second"),
        );
        let err = stale.check(&registered, HEAD).await.unwrap_err();
        assert!(err.contains("q1-second") && err.contains(OTHER), "{err}");
        let unpushed = Script::on("refs/heads/q1-second", String::new());
        let err = unpushed.check(&registered, HEAD).await.unwrap_err();
        assert!(err.contains("branch q1-second has no pushed head"), "{err}");
    }

    #[tokio::test]
    async fn a_branch_not_named_for_the_task_is_refused_before_the_remote_is_read() {
        let registered = task("q1-first", None);
        let long = format!("refs/heads/q1-{}", "a".repeat(300));
        let long: &'static str = Box::leak(long.into_boxed_str());
        for name in [
            "refs/heads/q999-other",
            "refs/heads/q10-other",
            "refs/heads/main",
            "refs/heads/codex/q1-second",
            long,
        ] {
            let script = Script::on(name, format!("{HEAD}\t{name}"));
            let err = script.check(&registered, HEAD).await.unwrap_err();
            assert!(
                err.contains("registered branch or named for task"),
                "{name}: {err}"
            );
            assert!(!script.listed(name), "{name}");
        }
    }

    #[tokio::test]
    async fn only_a_detached_head_falls_back_to_the_registered_branch() {
        let registered = task("q1-first", None);
        let detached = Script::on("HEAD", format!("{HEAD}\trefs/heads/q1-first"));
        detached.check(&registered, HEAD).await.unwrap();
        assert!(detached.listed("refs/heads/q1-first"));
        for name in [
            Err("fatal: bad revision"),
            Ok(b"refs/remotes/origin/q1-first".to_vec()),
            Ok(Vec::new()),
        ] {
            let mut script = Script::on("HEAD", format!("{HEAD}\trefs/heads/q1-first"));
            script.names = vec![name.clone()];
            let err = script.check(&registered, HEAD).await.unwrap_err();
            assert!(err.contains("Ready refused"), "{name:?}: {err}");
            assert!(!script.listed("refs/heads/q1-first"), "{name:?}");
        }
    }

    #[tokio::test]
    async fn the_registered_local_alias_maps_to_the_registered_branch() {
        let aliased = task("q1-first", Some("q1-first@w1"));
        let script = Script::on(
            "refs/heads/q1-first@w1",
            format!("{HEAD}\trefs/heads/q1-first"),
        );
        script.check(&aliased, HEAD).await.unwrap();
        assert!(script.listed("refs/heads/q1-first"));
    }

    #[tokio::test]
    async fn a_checkout_that_moves_during_the_check_is_refused() {
        let registered = task("q1-first", None);
        let remote = format!("{HEAD}\trefs/heads/q1-a");
        // The branch switches between the reads: origin/a is at HEAD, the tree ends on b.
        let mut switched = Script::on("refs/heads/q1-a", remote.clone());
        switched.names = vec![
            Ok(b"refs/heads/q1-a".to_vec()),
            Ok(b"refs/heads/q1-b".to_vec()),
        ];
        let err = switched.check(&registered, HEAD).await.unwrap_err();
        assert!(err.contains("changed branch or HEAD"), "{err}");
        // HEAD moves between the reads.
        let mut moved = Script::on("refs/heads/q1-a", remote.clone());
        moved.heads = vec![HEAD, OTHER];
        let err = moved.check(&registered, HEAD).await.unwrap_err();
        assert!(err.contains("changed branch or HEAD"), "{err}");
        // HEAD is not the one the Ready was stamped with.
        let stamped = Script::on("refs/heads/q1-a", remote);
        let err = stamped.check(&registered, OTHER).await.unwrap_err();
        assert!(err.contains("moved from"), "{err}");
    }

    /// A name is read byte for byte: trimming or lossy decoding must not turn an unpushed
    /// branch into the name of a pushed sibling (hgl-ai#2598).
    #[tokio::test]
    async fn a_branch_name_is_never_trimmed_or_repaired_into_a_pushed_sibling() {
        let registered = task("q1-first", None);
        let pushed = format!("{HEAD}\trefs/heads/q1-second");
        // A trailing no-break space is part of the name: it is no task branch, and the sibling's name is never looked up.
        let nbsp = Script::raw("refs/heads/q1-second\u{a0}".as_bytes(), pushed.clone());
        let err = nbsp.check(&registered, HEAD).await.unwrap_err();
        assert!(err.contains("registered branch or named for task"), "{err}");
        assert!(!nbsp.listed("refs/heads/q1-second"));
        assert!(!nbsp.listed_any());
        // A final 0xFF byte is no valid name, and no U+FFFD sibling is looked up.
        let lossy = format!("{HEAD}\trefs/heads/q1-second\u{fffd}");
        let invalid = Script::raw(b"refs/heads/q1-second\xff", lossy);
        let err = invalid.check(&registered, HEAD).await.unwrap_err();
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert!(!invalid.listed_any());
    }
}
