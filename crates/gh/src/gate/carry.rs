//! Prove a receipt can carry using the exact commits read from GitHub.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use hgl_ai_proto::Verdict;

type Proof<T> = Result<T, String>;

/// A merged commit counts when it is reachable from one of `bases`: `main`, and for a
/// receipt waiting on a train, the car ahead.
pub(super) async fn from_remote(
    url: &str,
    head: &str,
    bases: &[&str],
    verdicts: &BTreeMap<&str, Verdict>,
) -> Proof<Option<Vec<String>>> {
    for sha in std::iter::once(&head).chain(bases) {
        hgl_ai_proto::check_head(sha).map_err(|e| e.to_string())?;
    }
    // Use a disposable bare repository so neither a seat's checkout nor its refs are needed.
    let scratch = tempfile::tempdir().map_err(|e| format!("could not create Git scratch: {e}"))?;
    let git = scratch.path();
    success(
        git,
        &[
            "init",
            "--bare",
            "--quiet",
            "--template=",
            "--object-format=sha1",
        ],
    )
    .await?;
    let mut fetch = vec![
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-auto-gc",
        "--",
        url,
        head,
    ];
    fetch.extend_from_slice(bases);
    success(git, &fetch).await?;

    // ROLE-11 (HPH 2026-11-29, hgl-ai#231): a merge carries when what it merged is
    // reachable from `main`: a commit of `main`, or the head of a train car ahead once that
    // car has landed (the second parent of `main`'s merge of it).
    let mut rev_list = vec!["rev-list"];
    rev_list.extend_from_slice(bases);
    let base_history = success(git, &rev_list).await?;
    let base_history: BTreeSet<_> = base_history.lines().collect();
    let mut commit = head.to_string();
    let mut ancestors = Vec::new();
    loop {
        let info = success(
            git,
            &["show", "-s", "--no-notes", "--format=%T %P", &commit, "--"],
        )
        .await?;
        let fields: Vec<&str> = info.split_whitespace().collect();
        let [tree, parent, merged] = fields.as_slice() else {
            return Ok(None);
        };
        if !base_history.contains(merged) {
            return Ok(None);
        }
        // Inspect both the conflict paths and the difference from Git's automatic tree.
        // Checking the latter alone would miss a non-documentation conflict resolved by
        // committing the temporary conflict-marker tree.
        let automatic = run(
            git,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                parent,
                merged,
            ],
            Some(parent),
        )
        .await?;
        if !matches!(automatic.status.code(), Some(0 | 1)) {
            return Err(format!("git merge-tree exited with {}", automatic.status));
        }
        let mut fields = automatic.stdout.split(|&b| b == 0);
        let Some(auto_tree) = fields.next().and_then(|s| std::str::from_utf8(s).ok()) else {
            return Err("git merge-tree gave invalid output".into());
        };
        hgl_ai_proto::check_head(auto_tree)
            .map_err(|_| "git merge-tree gave invalid tree".to_string())?;
        let mut conflicts = BTreeSet::new();
        if automatic.status.code() == Some(1) {
            let mut terminated = false;
            for path in fields {
                if path.is_empty() {
                    terminated = true;
                    break;
                }
                if !documentation(path) {
                    return Ok(None);
                }
                conflicts.insert(path);
            }
            if conflicts.is_empty() || !terminated {
                return Err("git merge-tree gave invalid conflict paths".into());
            }
        }
        let diff = run(
            git,
            &[
                "diff-tree",
                "-r",
                "--no-renames",
                "--name-only",
                "-z",
                auto_tree,
                tree,
            ],
            None,
        )
        .await?;
        if !diff.status.success() {
            return Err(format!("git diff-tree exited with {}", diff.status));
        }
        if diff
            .stdout
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .any(|p| !conflicts.contains(p))
        {
            return Ok(None);
        }
        ancestors.push((*parent).to_string());
        match verdicts.get(parent) {
            Some(Verdict::Clean) => return Ok(Some(ancestors)),
            Some(Verdict::Findings) => return Ok(None),
            None => commit = (*parent).to_string(),
        }
    }
}

fn documentation(path: &[u8]) -> bool {
    path.starts_with(b"docs/") || path.ends_with(b".md")
}

async fn success(git: &Path, args: &[&str]) -> Proof<String> {
    stdout(args[0], run(git, args, None).await?)
}

fn stdout(command: &str, out: Output) -> Proof<String> {
    if !out.status.success() {
        // Git errors can contain the clone URL, including embedded credentials.
        return Err(format!("git {command} exited with {}", out.status));
    }
    String::from_utf8(out.stdout).map_err(|_| format!("git {command} gave invalid output"))
}

async fn run(git: &Path, args: &[&str], attr_source: Option<&str>) -> Proof<Output> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(git)
        .arg("--git-dir=.")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_GRAFT_FILE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_SHALLOW_FILE")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if args[0] != "fetch" {
        // Fetch uses the host's Git authentication. The remerge isolates host settings.
        cmd.args(["-c", "core.attributesFile=/dev/null"])
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_ATTR_SOURCE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git.join("unused-global-config"))
            .env("GIT_ATTR_NOSYSTEM", "1");
    }
    if let Some(commit) = attr_source {
        cmd.arg(format!("--attr-source={commit}"));
    }
    let command = args[0];
    tokio::time::timeout(Duration::from_secs(60), cmd.args(args).output())
        .await
        .map_err(|_| format!("git {command} timed out"))?
        .map_err(|e| format!("could not run git {command}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct History(tempfile::TempDir);

    impl History {
        fn new() -> Self {
            let repo = Self(tempfile::tempdir().unwrap());
            repo.git(&[
                "init",
                "--quiet",
                "--template=",
                "--object-format=sha1",
                "-b",
                "main",
            ]);
            repo.commit("common", "base");
            repo.git(&["switch", "-c", "pr"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .current_dir(self.0.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    self.0.path().join("unused-global-config"),
                )
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }

        fn commit(&self, file: &str, contents: &str) -> String {
            std::fs::create_dir_all(self.0.path().join(file).parent().unwrap()).unwrap();
            std::fs::write(self.0.path().join(file), contents).unwrap();
            self.git(&["add", file]);
            self.git(&["commit", "-m", contents]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn advance_main(&self, file: &str, contents: &str) -> String {
            self.git(&["switch", "main"]);
            let main = self.commit(file, contents);
            self.git(&["switch", "pr"]);
            main
        }

        async fn carry(&self, candidates: &[&str]) -> Option<String> {
            from_remote(
                self.0.path().to_str().unwrap(),
                &self.git(&["rev-parse", "HEAD"]),
                &[&self.git(&["rev-parse", "main"])],
                &candidates
                    .iter()
                    .map(|&head| (head, Verdict::Clean))
                    .collect(),
            )
            .await
            .unwrap()
            .and_then(|mut ancestors| ancestors.pop())
        }
    }

    #[tokio::test]
    async fn carries_docs_conflicts_but_rejects_code_conflicts_and_edits() {
        for file in ["docs/guide.txt", "nested/guide.md"] {
            let repo = History::new();
            repo.commit(file, "base");
            repo.git(&["switch", "main"]);
            repo.commit(file, "base");
            repo.git(&["switch", "pr"]);
            let reviewed = repo.commit(file, "pr");
            repo.advance_main(file, "main");
            repo.advance_main("ordinary.rs", "main code");
            repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", "main"]);
            assert_eq!(
                repo.carry(&[&reviewed]).await.as_deref(),
                Some(reviewed.as_str())
            );

            std::fs::write(repo.0.path().join("ordinary.rs"), "manual edit").unwrap();
            repo.git(&["commit", "-a", "--amend", "--no-edit"]);
            assert_eq!(repo.carry(&[&reviewed]).await, None);
        }

        let repo = History::new();
        repo.commit("guide.md", "base");
        repo.commit("code.rs", "base");
        repo.git(&["switch", "main"]);
        repo.commit("guide.md", "base");
        repo.commit("code.rs", "base");
        repo.git(&["switch", "pr"]);
        repo.commit("guide.md", "pr");
        let reviewed = repo.commit("code.rs", "pr");
        repo.advance_main("guide.md", "main");
        repo.advance_main("code.rs", "main");
        repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", "main"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
    }

    #[tokio::test]
    async fn rejects_unconflicted_documentation_edits() {
        let repo = History::new();
        let reviewed = repo.commit("guide.md", "reviewed");
        repo.advance_main("main", "change");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        std::fs::write(repo.0.path().join("guide.md"), "unreviewed").unwrap();
        repo.git(&["commit", "-a", "--amend", "--no-edit"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);

        let repo = History::new();
        repo.git(&["switch", "main"]);
        repo.commit("conflict.md", "base");
        repo.git(&["switch", "pr"]);
        repo.git(&["merge", "--ff-only", "main"]);
        let reviewed = repo.commit("conflict.md", "reviewed");
        repo.advance_main("conflict.md", "main");
        repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", "main"]);
        assert_eq!(
            repo.carry(&[&reviewed]).await.as_deref(),
            Some(reviewed.as_str())
        );
        std::fs::write(repo.0.path().join("unrelated.md"), "unreviewed").unwrap();
        repo.git(&["add", "unrelated.md"]);
        repo.git(&["commit", "--amend", "--no-edit"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
    }

    #[tokio::test]
    async fn rejects_committed_code_markers_and_reversed_parents() {
        let repo = History::new();
        let reviewed = repo.commit("common", "reviewed");
        let main = repo.advance_main("common", "main");
        let output = std::process::Command::new("git")
            .current_dir(repo.0.path())
            .args(["merge-tree", "--write-tree", &reviewed, &main])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let tree = String::from_utf8(output.stdout).unwrap();
        let tree = tree.lines().next().unwrap();
        let merge = repo.git(&[
            "commit-tree",
            tree,
            "-p",
            &reviewed,
            "-p",
            &main,
            "-m",
            "markers",
        ]);
        repo.git(&["reset", "--hard", &merge]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);

        repo.git(&["switch", "main"]);
        repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", &reviewed]);
        let reversed = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["switch", "pr"]);
        repo.git(&["reset", "--hard", &reversed]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
    }

    /// The owner's ruling for train merges (HPH 2026-11-29, hgl-ai#231): a car's
    /// conflict-free merge of the car ahead carries its receipt once the car ahead's head is
    /// reachable from `main`, not before; a car ahead that conflicts does not.
    #[tokio::test]
    async fn a_train_merge_carries_once_the_car_ahead_landed() {
        let repo = History::new();
        // The car ahead, A, off `main`.
        repo.git(&["switch", "-c", "ahead", "main"]);
        let a = repo.commit("ahead", "car ahead");
        // This car, B, reviewed at its own head, then the train merges A into it.
        repo.git(&["switch", "pr"]);
        let reviewed = repo.commit("pr", "reviewed");
        repo.git(&["merge", "--no-ff", "--no-edit", "ahead"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None, "A not on main yet");
        // A lands: `main` merges it, A its second parent.
        repo.git(&["switch", "main"]);
        repo.git(&["merge", "--no-ff", "--no-edit", "ahead"]);
        assert_ne!(repo.git(&["rev-parse", "HEAD^1"]), a);
        repo.git(&["switch", "pr"]);
        assert_eq!(
            repo.carry(&[&reviewed]).await.as_deref(),
            Some(reviewed.as_str())
        );
        // A car ahead that conflicts with this one does not carry, landed or not.
        repo.git(&["switch", "-c", "clash", "main"]);
        repo.commit("pr", "the car ahead's version");
        repo.git(&["switch", "-c", "pr2", &reviewed]);
        repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", "clash"]);
        repo.git(&["switch", "main"]);
        repo.git(&["merge", "--no-ff", "--no-edit", "clash"]);
        repo.git(&["switch", "pr2"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
    }

    #[tokio::test]
    async fn carries_across_only_clean_first_parent_merges_of_main() {
        let repo = History::new();
        let reviewed = repo.commit("pr", "reviewed");
        let old_main = repo.advance_main("main", "advance");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        assert_eq!(
            repo.carry(&[&reviewed]).await.as_deref(),
            Some(reviewed.as_str())
        );
        assert_eq!(repo.carry(&[&old_main]).await, None);

        let first_merge = repo.git(&["rev-parse", "HEAD"]);
        repo.advance_main("main", "advance again");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        assert_eq!(
            repo.carry(&[&reviewed]).await.as_deref(),
            Some(reviewed.as_str())
        );
        assert_eq!(
            repo.carry(&[&reviewed, &first_merge]).await.as_deref(),
            Some(first_merge.as_str())
        );

        repo.commit("pr", "an intervening change");
        assert_eq!(repo.carry(&[&reviewed]).await, None);
        let main = repo.advance_main("main", "third advance");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);

        repo.git(&["switch", "-c", "topic", &main]);
        repo.commit("topic", "unreviewed branch");
        repo.git(&["switch", "pr"]);
        let before_topic = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["merge", "--no-ff", "--no-edit", "topic"]);
        assert_eq!(repo.carry(&[&before_topic]).await, None);
    }

    #[tokio::test]
    async fn rejects_conflicts_and_edits_in_a_merge() {
        let repo = History::new();
        let reviewed = repo.commit("common", "pr version");
        repo.advance_main("common", "main version");
        // Reproduce a resolved conflict using the first parent's version.
        repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", "main"]);
        let resolved = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);

        repo.advance_main("main", "unrelated advance");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
        assert_eq!(
            repo.carry(&[&resolved]).await.as_deref(),
            Some(resolved.as_str())
        );

        std::fs::write(repo.0.path().join("common"), "edited in merge").unwrap();
        repo.git(&["commit", "-a", "--amend", "--no-edit"]);
        assert_eq!(repo.carry(&[&resolved]).await, None);
    }

    #[tokio::test]
    async fn rejects_a_merge_resolved_by_user_attributes() {
        let repo = History::new();
        let reviewed = repo.commit("common", "pr version\n");
        repo.advance_main("common", "main version\n");
        let attributes = repo.0.path().join("merge-attributes");
        std::fs::write(&attributes, "* merge=union\n").unwrap();
        repo.git(&[
            "-c",
            &format!("core.attributesFile={}", attributes.display()),
            "merge",
            "--no-ff",
            "--no-edit",
            "main",
        ]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
    }

    #[tokio::test]
    async fn each_merge_uses_its_first_parents_tracked_attributes() {
        let repo = History::new();
        repo.advance_main(".gitattributes", "common merge=union\n");
        repo.git(&["merge", "--ff-only", "main"]);
        let reviewed = repo.commit("common", "pr version\n");
        repo.advance_main("common", "main version\n");
        // This update merges cleanly with the first parent's union driver. It changes the
        // attributes for later merges to use the text driver.
        repo.advance_main(".gitattributes", "common merge=text\n");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        repo.advance_main("main", "further advance");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);

        assert_eq!(
            repo.carry(&[&reviewed]).await.as_deref(),
            Some(reviewed.as_str())
        );
    }
}
