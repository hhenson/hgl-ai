//! Prove a receipt can carry using the exact commits read from GitHub.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use hgl_ai_proto::Verdict;

use super::{FileList, RECEIPT_CARRY_REPO, matches_update, moved_in};
use crate::land::history::{GitRead, Prediction, fetch_commits_as, predict_in, run};

type Proof<T> = Result<T, String>;

mod patch;
pub(crate) use patch::{SamePatch, same_patch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Policy<'a> {
    Review(&'a [String]),
    Signoff,
}

/// A proven chain from the head to a reviewed commit.
pub(crate) struct Chain {
    /// The first-parent commits from the head's parent to the reviewed commit, which is last.
    pub(crate) ancestors: Vec<String>,
    /// The declared generated files (not documentation) the chain changed, which only a
    /// declaration lets it carry; empty when it would carry without one (hgl-ai#1750).
    pub(super) generated: BTreeSet<String>,
}

/// A merged commit counts when it is reachable from one of `bases`: `main`, and for a
/// receipt waiting on a train, the car ahead.
pub(super) async fn from_remote(
    url: &str,
    head: &str,
    bases: &[&str],
    verdicts: &BTreeMap<&str, Verdict>,
    token: Option<&str>,
    policy: Policy<'_>,
) -> Proof<Option<Vec<String>>> {
    Ok(
        from_remote_declared(url, head, bases, verdicts, token, policy, &[])
            .await?
            .map(|chain| chain.ancestors),
    )
}

/// [`from_remote`] where the repository declares `generated` files (hgl-ai#1750): a commit
/// that changes only those files, and a merge whose conflicts, edits and overlap with
/// `main` are in documentation or those files, also carry. What only the declaration let
/// through is named in the chain. It applies to review carries only.
pub(super) async fn from_remote_declared(
    url: &str,
    head: &str,
    bases: &[&str],
    verdicts: &BTreeMap<&str, Verdict>,
    token: Option<&str>,
    policy: Policy<'_>,
    generated: &[String],
) -> Proof<Option<Chain>> {
    from_remote_declared_as(
        url,
        head,
        bases,
        verdicts,
        GitRead::Github(token),
        policy,
        generated,
    )
    .await
}

/// [`from_remote_declared`] fetching with `auth`: another forge's profile header for
/// HTTP(S), transport credentials for SSH, or GitHub's credential (hgl-ai#1898).
pub(super) async fn from_remote_declared_as(
    url: &str,
    head: &str,
    bases: &[&str],
    verdicts: &BTreeMap<&str, Verdict>,
    auth: GitRead<'_>,
    policy: Policy<'_>,
    generated: &[String],
) -> Proof<Option<Chain>> {
    let mut wanted = vec![head];
    wanted.extend_from_slice(bases);
    let scratch = fetch_commits_as(url, &wanted, auth)
        .await
        .map_err(|e| e.to_string())?;
    in_history(scratch.path(), head, bases, verdicts, policy, generated).await
}

async fn in_history(
    git: &Path,
    head: &str,
    bases: &[&str],
    verdicts: &BTreeMap<&str, Verdict>,
    policy: Policy<'_>,
    generated: &[String],
) -> Proof<Option<Chain>> {
    // ROLE-11 (HPH 2026-11-29, hgl-ai#231): a merge carries when what it merged is
    // reachable from `main`: a commit of `main`, or the head of a train car ahead once that
    // car has landed (the second parent of `main`'s merge of it).
    let mut rev_list = vec!["rev-list"];
    rev_list.extend_from_slice(bases);
    let base_history = success(git, &rev_list).await?;
    let base_history: BTreeSet<_> = base_history.lines().collect();
    prove(git, head, bases, &base_history, verdicts, policy, generated).await
}

/// Run the same review walk in the checkout already held by Land.
pub(crate) async fn review_in(
    git: &Path,
    head: &str,
    main: &str,
    verdicts: &BTreeMap<&str, Verdict>,
    global_paths: &[String],
    generated: &[String],
) -> Proof<Option<Chain>> {
    in_history(
        git,
        head,
        &[main],
        verdicts,
        Policy::Review(global_paths),
        generated,
    )
    .await
}

impl Chain {
    /// A declaration only matters when the walk needed one of its paths.
    pub(crate) fn generated(
        self,
        declared: &[hgl_ai_build_client::recipe::Generated],
    ) -> Option<super::generated::GeneratedCarry> {
        (!self.generated.is_empty()).then(|| {
            super::generated::GeneratedCarry::new(declared, self.ancestors, &self.generated)
        })
    }
}

/// Git proof for the specific head and main inspected by `land check`. A review
/// may survive a documentation conflict. A sign-off also needs identical objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainMerge {
    pub head: String,
    pub main: String,
    pub parent: String,
    pub signoff: bool,
}

/// Use the gate's proof in the caller's scratch. Only the immediate parent and
/// present main qualify here. No generated-file exception without its build proof.
pub(crate) async fn main_merge(
    git: &Path,
    repo: &str,
    head: &str,
    main: &str,
    global_paths: &[String],
    check_signoff: bool,
) -> Proof<Option<MainMerge>> {
    let Some(merge) = main_merge_in(git, repo, head, main, global_paths, check_signoff).await?
    else {
        return Ok(None);
    };
    // The offline signer check has only the scratch history.
    if repo != RECEIPT_CARRY_REPO {
        let merge_bases = success(git, &["merge-base", "--all", &merge.parent, main]).await?;
        let [base] = merge_bases.split_whitespace().collect::<Vec<_>>()[..] else {
            return Ok(None);
        };
        let mine = files_since(git, base, &merge.parent).await?;
        let theirs = files_since(git, base, main).await?;
        if moved_in(&mine, &theirs, global_paths).is_some() {
            return Ok(None);
        }
    }
    Ok(Some(merge))
}

/// Land must use the same two provider comparisons as the gate, including
/// their completeness limits, even when the scratch contains both trees.
pub(crate) async fn landing_merge(
    (forge, compared): (&impl crate::forge::Forge, &crate::land::check::Compared),
    git: &Path,
    repo: &str,
    head: &str,
    main: &str,
    global_paths: &[String],
    check_signoff: bool,
) -> Proof<Option<MainMerge>> {
    let Some(merge) = main_merge_in(git, repo, head, main, global_paths, check_signoff).await?
    else {
        return Ok(None);
    };
    if repo != RECEIPT_CARRY_REPO {
        let (mine, theirs) = super::update_files((forge, compared), repo, &merge.parent, main)
            .await
            .map_err(|e| e.to_string())?;
        if moved_in(&mine, &theirs, global_paths).is_some() {
            return Ok(None);
        }
    }
    Ok(Some(merge))
}

async fn main_merge_in(
    git: &(impl HistoryRead + ?Sized),
    repo: &str,
    head: &str,
    main: &str,
    global_paths: &[String],
    check_signoff: bool,
) -> Proof<Option<MainMerge>> {
    let metadata = success(
        git,
        &["show", "-s", "--no-notes", "--format=%H %T %P", head, "--"],
    )
    .await?;
    let [sha, tree, parent, merged] = metadata.split_whitespace().collect::<Vec<_>>()[..] else {
        return Ok(None);
    };
    if sha != head || merged != main {
        return Ok(None);
    }
    let bases = [main];
    let history = BTreeSet::from(bases);
    // Prove what can carry from this parent. The caller still requires its actual
    // independent receipt or sign-off, including any delta base and later findings.
    let candidate = BTreeMap::from([(parent, Verdict::Clean)]);
    let proof = |policy| prove(git, head, &bases, &history, &candidate, policy, &[]);
    if repo == RECEIPT_CARRY_REPO {
        if proof(Policy::Review(global_paths)).await?.is_none() {
            return Ok(None);
        }
    } else {
        let commit = crate::forge::CommitMeta {
            sha: sha.into(),
            tree: Some(tree.into()),
            parents: vec![parent.into(), merged.into()],
        };
        if !matches_update(&commit, parent, main, head, git.predict(parent, main))
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(None);
        }
    }
    Ok(Some(MainMerge {
        head: head.into(),
        main: main.into(),
        parent: parent.into(),
        signoff: check_signoff && proof(Policy::Signoff).await?.is_some(),
    }))
}

async fn files_since(git: &(impl HistoryRead + ?Sized), base: &str, to: &str) -> Proof<FileList> {
    let files = changed_paths(git, base, to)
        .await?
        .into_iter()
        .map(String::from_utf8)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "invalid UTF-8 in changed paths".to_string())?;
    Ok(FileList { files, whole: true })
}

trait HistoryRead: Sync {
    fn predict(
        &self,
        head: &str,
        main: &str,
    ) -> impl Future<Output = crate::Result<Prediction>> + Send;
    fn merge_tree(
        &self,
        head: &str,
        main: &str,
    ) -> impl Future<Output = crate::Result<Prediction>> + Send;
    fn patch_id(&self, diff: &[u8]) -> impl Future<Output = Proof<String>> + Send;
    fn read(
        &self,
        args: &[&str],
        source: Option<&str>,
    ) -> impl Future<Output = crate::Result<std::process::Output>> + Send;
}

impl HistoryRead for Path {
    async fn predict(&self, head: &str, main: &str) -> crate::Result<Prediction> {
        predict_in(self, head, main).await
    }
    async fn merge_tree(&self, head: &str, main: &str) -> crate::Result<Prediction> {
        crate::land::history::merge_tree(self, head, main).await
    }
    async fn patch_id(&self, diff: &[u8]) -> Proof<String> {
        crate::forge::git::patch_id(self, diff)
            .await
            .map_err(|e| e.to_string())
    }
    async fn read(
        &self,
        args: &[&str],
        source: Option<&str>,
    ) -> crate::Result<std::process::Output> {
        run(self, args, source).await
    }
}

async fn prove(
    git: &(impl HistoryRead + ?Sized),
    head: &str,
    bases: &[&str],
    base_history: &BTreeSet<&str>,
    verdicts: &BTreeMap<&str, Verdict>,
    policy: Policy<'_>,
    generated: &[String],
) -> Proof<Option<Chain>> {
    let (global_paths, declared): (_, BTreeSet<&[u8]>) = match policy {
        Policy::Review(paths) => (paths, generated.iter().map(|g| g.as_bytes()).collect()),
        Policy::Signoff => (&[][..], BTreeSet::new()),
    };
    // Documentation carries by ruling; a declared file carries only with a passing check.
    let allowed = |path: &[u8]| documentation(path) || declared.contains(path);
    let mut relied: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut commit = head.to_string();
    let mut ancestors = Vec::new();
    loop {
        let info = success(
            git,
            &["show", "-s", "--no-notes", "--format=%T %P", &commit, "--"],
        )
        .await?;
        let fields: Vec<&str> = info.split_whitespace().collect();
        if let [_, parent] = fields.as_slice()
            && !declared.is_empty()
        {
            // A commit on the branch that changes declared generated files alone.
            let changed = changed_paths(git, parent, &commit).await?;
            if changed.is_empty() || !changed.iter().all(|p| declared.contains(p.as_slice())) {
                return Ok(None);
            }
            // Documentation carries by the merge rule only; here a declared file of any
            // kind relies on its step.
            rely(
                &mut relied,
                &declared,
                changed.iter().map(Vec::as_slice),
                false,
            );
            if ancestors.is_empty() {
                // No merge above this commit checks the branch against `main`: do it for the
                // head, as a merge would (hgl-ai#606). Merges lower in the chain check theirs.
                for base in bases {
                    let Some(overlap) =
                        disjoint_changes(git, &commit, base, global_paths, &declared).await?
                    else {
                        return Ok(None);
                    };
                    rely(
                        &mut relied,
                        &declared,
                        overlap.iter().map(Vec::as_slice),
                        true,
                    );
                }
            }
            ancestors.push((*parent).to_string());
            match verdicts.get(parent) {
                Some(Verdict::Clean) => return Ok(Some(chain(ancestors, relied))),
                Some(Verdict::Findings) => return Ok(None),
                None => commit = (*parent).to_string(),
            }
            continue;
        }
        let [tree, parent, merged] = fields.as_slice() else {
            return Ok(None);
        };
        if !base_history.contains(merged) {
            return Ok(None);
        }
        // Inspect both the conflict paths and the difference from Git's automatic tree.
        // Checking the latter alone would miss a non-documentation conflict resolved by
        // committing the temporary conflict-marker tree.
        let automatic = git
            .read(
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
            .await
            .map_err(|e| e.to_string())?;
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
        if policy == Policy::Signoff {
            if !automatic.status.success()
                || auto_tree != *tree
                || !same_changes(git, parent, merged, tree).await?
            {
                return Ok(None);
            }
        } else if automatic.status.code() == Some(1) {
            let mut terminated = false;
            for path in fields {
                if path.is_empty() {
                    terminated = true;
                    break;
                }
                if !allowed(path) {
                    return Ok(None);
                }
                conflicts.insert(path);
            }
            if conflicts.is_empty() || !terminated {
                return Err("git merge-tree gave invalid conflict paths".into());
            }
        }
        // A conflict-free merge does not mean a reviewed edit still behaves as reviewed: main
        // may change what it means from another line of the same file (hgl-ai#606).
        if matches!(policy, Policy::Review(_)) {
            let Some(overlap) =
                disjoint_changes(git, parent, merged, global_paths, &declared).await?
            else {
                return Ok(None);
            };
            rely(
                &mut relied,
                &declared,
                overlap.iter().map(Vec::as_slice),
                true,
            );
        }
        if matches!(policy, Policy::Review(_)) && auto_tree != *tree {
            let diff = output(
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
            )
            .await?;
            let edited: Vec<&[u8]> = diff.split(|&b| b == 0).filter(|p| !p.is_empty()).collect();
            if edited
                .iter()
                .any(|p| !conflicts.contains(p) && !declared.contains(p))
            {
                return Ok(None);
            }
            // A conflict resolution is the documentation rule's; any other edit is not.
            rely(
                &mut relied,
                &declared,
                edited.iter().copied().filter(|p| !conflicts.contains(p)),
                false,
            );
        }
        rely(&mut relied, &declared, conflicts.iter().copied(), true);
        ancestors.push((*parent).to_string());
        match verdicts.get(parent) {
            Some(Verdict::Clean) => return Ok(Some(chain(ancestors, relied))),
            Some(Verdict::Findings) => return Ok(None),
            None => commit = (*parent).to_string(),
        }
    }
}

/// A clean auto-merge can still change an approved file. Compare the PR's
/// changes on both bases, including paths, modes and full object IDs.
async fn same_changes(
    git: &(impl HistoryRead + ?Sized),
    parent: &str,
    merged: &str,
    tree: &str,
) -> Proof<bool> {
    let bases = success(git, &["merge-base", "--all", parent, merged]).await?;
    let [base] = bases.split_whitespace().collect::<Vec<_>>()[..] else {
        return Ok(false);
    };
    let changes = |from, to| {
        [
            "diff-tree",
            "-r",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "--no-commit-id",
            "-z",
            from,
            to,
            "--",
        ]
    };
    Ok(output(git, &changes(base, parent)).await? == output(git, &changes(merged, tree)).await?)
}

/// Record the declared generated files among `paths` that a carry relies on. With
/// `docs_carry`, documentation is the documentation rule's and needs no step.
fn rely<'a>(
    relied: &mut BTreeSet<Vec<u8>>,
    declared: &BTreeSet<&[u8]>,
    paths: impl Iterator<Item = &'a [u8]>,
    docs_carry: bool,
) {
    relied.extend(
        paths
            .filter(|p| declared.contains(p) && !(docs_carry && documentation(p)))
            .map(<[u8]>::to_vec),
    );
}

fn chain(ancestors: Vec<String>, relied: BTreeSet<Vec<u8>>) -> Chain {
    Chain {
        ancestors,
        generated: relied
            .iter()
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect(),
    }
}

/// The files both sides changed, when main's changes since the merge base touch no file the
/// pull request changed but `allowed` ones: documentation (its conflict resolutions carry by
/// ruling, hgl-ai#215) and declared generated files. `None` when another file overlaps. With
/// no single merge base nothing is shown, so nothing carries.
async fn disjoint_changes(
    git: &(impl HistoryRead + ?Sized),
    parent: &str,
    merged: &str,
    global_paths: &[String],
    declared: &BTreeSet<&[u8]>,
) -> Proof<Option<BTreeSet<Vec<u8>>>> {
    let bases = success(git, &["merge-base", "--all", parent, merged]).await?;
    let [base] = bases.split_whitespace().collect::<Vec<_>>()[..] else {
        return Ok(None);
    };
    let mine = changed_paths(git, base, parent).await?;
    let theirs = changed_paths(git, base, merged).await?;
    if theirs
        .iter()
        .any(|path| global_paths.iter().any(|p| path.starts_with(p.as_bytes())))
    {
        return Ok(None);
    }
    let overlap: BTreeSet<Vec<u8>> = mine.intersection(&theirs).cloned().collect();
    Ok(overlap
        .iter()
        .all(|path| documentation(path) || declared.contains(path.as_slice()))
        .then_some(overlap))
}

async fn changed_paths(
    git: &(impl HistoryRead + ?Sized),
    base: &str,
    to: &str,
) -> Proof<BTreeSet<Vec<u8>>> {
    let paths = output(
        git,
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-only",
            "--no-commit-id",
            "-z",
            base,
            to,
            "--",
        ],
    )
    .await?;
    Ok(paths
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

fn documentation(path: &[u8]) -> bool {
    path.starts_with(b"docs/") || path.ends_with(b".md")
}

async fn success(git: &(impl HistoryRead + ?Sized), args: &[&str]) -> Proof<String> {
    String::from_utf8(output(git, args).await?)
        .map_err(|_| format!("git {} gave invalid output", args[0]))
}

async fn output(git: &(impl HistoryRead + ?Sized), args: &[&str]) -> Proof<Vec<u8>> {
    let out = git.read(args, None).await.map_err(|e| e.to_string())?;
    if !out.status.success() {
        // Git errors can contain the clone URL, including embedded credentials.
        return Err(format!("git {} exited with {}", args[0], out.status));
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod scripted {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[derive(Default)]
    struct Git<'a> {
        parents: &'a str,
        theirs: &'a str,
        conflict: &'a str,
        edits: &'a str,
        changed: bool,
    }

    impl HistoryRead for Git<'_> {
        async fn predict(&self, _: &str, _: &str) -> crate::Result<Prediction> {
            Ok(Prediction::Clean("a".repeat(40)))
        }
        async fn merge_tree(&self, a: &str, b: &str) -> crate::Result<Prediction> {
            self.predict(a, b).await
        }
        async fn patch_id(&self, diff: &[u8]) -> Proof<String> {
            Ok(String::from_utf8(diff.to_vec()).unwrap())
        }
        async fn read(
            &self,
            args: &[&str],
            source: Option<&str>,
        ) -> crate::Result<std::process::Output> {
            let tree = "a".repeat(40);
            let mut status = 0;
            let stdout = match args {
                ["show", .., "--format=%H %T %P", head, "--"] => {
                    format!("{head} {tree} {}", self.parents)
                }
                ["show", .., "--format=%T %P", _, "--"] => format!("{tree} {}", self.parents),
                ["diff-tree", "-r", "--raw", .., from, _, "--"] | ["diff", .., from, _, "--"] => {
                    if self.changed && *from != "base" {
                        "changed".into()
                    } else {
                        "same".into()
                    }
                }
                ["diff-tree", .., "reviewed", "head", "--"] => format!("{}\0", self.edits),
                ["diff-tree", .., to] if *to == tree => format!("{}\0", self.edits),
                ["merge-tree", .., "reviewed", "main"] => {
                    assert_eq!(source, Some("reviewed"));
                    status = i32::from(!self.conflict.is_empty());
                    let auto = if self.edits.is_empty() {
                        tree
                    } else {
                        "b".repeat(40)
                    };
                    format!("{auto}\0{}\0\0", self.conflict)
                }
                ["merge-base", "--all", _, _] => "base".into(),
                ["diff-tree", .., "base", "reviewed" | "head", "--"] => "lib.rs\0".into(),
                ["diff-tree", .., "base", _, "--"] => format!("{}\0", self.theirs),
                _ => panic!("unexpected read {args:?}"),
            };
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(status << 8),
                stdout: stdout.into(),
                stderr: vec![],
            })
        }
    }

    #[tokio::test]
    async fn remerge_edits_and_regeneration_require_the_declared_files() {
        let verdicts = BTreeMap::from([("reviewed", Verdict::Clean)]);
        for parents in ["reviewed main", "reviewed"] {
            for (edits, ok) in [
                ("index.json", true),
                ("code.rs", false),
                ("notes.md", false),
            ] {
                let git = Git {
                    parents,
                    edits,
                    theirs: "other.rs",
                    ..Default::default()
                };
                let result = prove(
                    &git,
                    "head",
                    &["main"],
                    &BTreeSet::from(["main"]),
                    &verdicts,
                    Policy::Review(&[]),
                    &["index.json".into()],
                )
                .await
                .unwrap();
                assert_eq!(
                    result.map(|c| c.generated),
                    ok.then(|| BTreeSet::from(["index.json".into()]))
                );
            }
        }
    }

    #[tokio::test]
    async fn main_merge_checks_the_global_paths_and_signoff_objects() {
        for changed in [false, true] {
            let git = Git {
                parents: "reviewed main",
                theirs: "deps/lib.rs",
                changed,
                ..Default::default()
            };
            let carried = main_merge_in(&git, RECEIPT_CARRY_REPO, "head", "main", &[], true)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(carried.signoff, !changed);
            assert!(
                main_merge_in(
                    &git,
                    RECEIPT_CARRY_REPO,
                    "head",
                    "main",
                    &["deps/".into()],
                    true
                )
                .await
                .unwrap()
                .is_none()
            );
            assert!(
                main_merge_in(&git, "alpha", "head", "other", &[], true)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn shared_file_needs_an_identical_patch_and_no_global_overlap() {
        let head = "a".repeat(40);
        let main = "d".repeat(40);
        let parents = format!("reviewed {main}");
        let verdicts = BTreeMap::from([("reviewed", Verdict::Clean)]);
        for (changed, global, ok) in [
            (false, vec![], true),
            (true, vec![], false),
            (false, vec!["lib".into()], false),
        ] {
            let git = Git {
                parents: &parents,
                theirs: "lib.rs",
                changed,
                ..Default::default()
            };
            assert_eq!(
                patch::same_patch_in(&git, &head, &main, &global, &verdicts)
                    .await
                    .unwrap()
                    .is_some(),
                ok
            );
        }
    }

    #[tokio::test]
    async fn carry_requires_a_reviewed_first_parent_and_disjoint_code() {
        for (parents, theirs, conflict, verdict, allowed) in [
            ("reviewed main", "other.rs", "", Verdict::Clean, true),
            (
                "reviewed main",
                "other.rs",
                "notes.md",
                Verdict::Clean,
                true,
            ),
            ("reviewed main", "other.rs", "lib.rs", Verdict::Clean, false),
            ("reviewed main", "lib.rs", "", Verdict::Clean, false),
            ("reviewed main", "other.rs", "", Verdict::Findings, false),
            ("main reviewed", "other.rs", "", Verdict::Clean, false),
            ("reviewed topic", "other.rs", "", Verdict::Clean, false),
        ] {
            let chain = prove(
                &Git {
                    parents,
                    theirs,
                    conflict,
                    ..Default::default()
                },
                "head",
                &["main"],
                &BTreeSet::from(["main"]),
                &BTreeMap::from([("reviewed", verdict)]),
                Policy::Review(&[]),
                &[],
            )
            .await
            .unwrap();
            assert_eq!(
                chain.map(|c| c.ancestors),
                allowed.then(|| vec!["reviewed".to_owned()])
            );
        }
    }
}

#[cfg(all(test, feature = "integration-tests"))]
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
            self.git_with_input(args, std::process::Stdio::null())
        }

        fn git_with_input(&self, args: &[&str], input: std::process::Stdio) -> String {
            let out = std::process::Command::new("git")
                .stdin(input)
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
                None,
                Policy::Review(&[]),
            )
            .await
            .unwrap()
            .and_then(|mut ancestors| ancestors.pop())
        }

        /// The chain `carry` finds when the repository declares `generated`, as the reviewed
        /// commit and the declared files it relied on.
        async fn carry_declared(
            &self,
            candidates: &[&str],
            generated: &[&str],
        ) -> Option<(String, Vec<String>)> {
            from_remote_declared(
                self.0.path().to_str().unwrap(),
                &self.git(&["rev-parse", "HEAD"]),
                &[&self.git(&["rev-parse", "main"])],
                &candidates
                    .iter()
                    .map(|&head| (head, Verdict::Clean))
                    .collect(),
                None,
                Policy::Review(&[]),
                &generated
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap()
            .map(|c| {
                (
                    c.ancestors.last().cloned().unwrap(),
                    c.generated.into_iter().collect(),
                )
            })
        }
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn land_check_same_patch_checks_context_globals_and_the_entire_merge_chain() {
        let original = (1..=40).map(|i| format!("line {i}\n")).collect::<String>();
        let history = |path: &str, edit: &str, replacement: &str| {
            let repo = History::new();
            repo.commit(path, &original);
            repo.git(&["switch", "main"]);
            repo.git(&["merge", "--ff-only", "pr"]);
            repo.git(&["switch", "pr"]);
            let reviewed = repo.commit(path, &original.replace("line 10", "pr"));
            let main = repo.advance_main(path, &original.replace(edit, replacement));
            repo.git(&["merge", "--no-edit", "main"]);
            (repo, reviewed, main)
        };
        let global = ["Cargo.lock".into(), "rules/".into()];
        for (path, edit, replacement) in [
            ("code", "line 12", "main"),
            ("code", "line 13", "line 13 "),
            ("Cargo.lock", "line 30", "main"),
            ("rules/code", "line 30", "main"),
        ] {
            let (repo, reviewed, main) = history(path, edit, replacement);
            let git = repo.0.path().join(".git");
            let head = repo.git(&["rev-parse", "HEAD"]);
            let candidates = BTreeMap::from([(reviewed.as_str(), Verdict::Clean)]);
            assert!(
                same_patch(&git, &head, &main, &global, &candidates)
                    .await
                    .unwrap()
                    .is_none(),
                "{path} {edit}"
            );
        }
        let (repo, reviewed, main) = history("code", "line 14", "main");
        let git = repo.0.path().join(".git");
        let first = repo.git(&["rev-parse", "HEAD"]);
        let mut candidates = BTreeMap::from([(reviewed.as_str(), Verdict::Clean)]);
        let proof = same_patch(&git, &first, &main, &global, &candidates)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(proof.shared, "code");
        assert_eq!(proof.tree, repo.git(&["rev-parse", "HEAD^{tree}"]));
        assert!(
            !same_changes(git.as_path(), &reviewed, &main, &proof.tree)
                .await
                .unwrap()
        );
        let next = repo.advance_main(
            "code",
            &original
                .replace("line 14", "main")
                .replace("line 30", "later"),
        );
        repo.git(&["merge", "--no-edit", "main"]);
        let head = repo.git(&["rev-parse", "HEAD"]);
        let proof = same_patch(&git, &head, &next, &global, &candidates)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(proof.ancestors, [first.clone(), reviewed.clone()]);
        assert!(
            same_patch(&git, &head, &main, &global, &candidates)
                .await
                .unwrap()
                .is_none()
        );
        candidates.insert(&first, Verdict::Findings);
        assert!(
            same_patch(&git, &head, &next, &global, &candidates)
                .await
                .unwrap()
                .is_none()
        );
        candidates.remove(first.as_str());
        std::fs::write(repo.0.path().join("extra.md"), "manual").unwrap();
        repo.git(&["add", "extra.md"]);
        repo.git(&["commit", "--amend", "--no-edit"]);
        let edited = repo.git(&["rev-parse", "HEAD"]);
        assert!(
            same_patch(&git, &edited, &next, &global, &candidates)
                .await
                .unwrap()
                .is_none()
        );
        let extra = repo.commit("extra.md", "more");
        assert!(
            same_patch(&git, &extra, &next, &global, &candidates)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn land_check_same_patch_proves_the_landing_when_main_advances() {
        let repo = History::new();
        let original = (1..=40).map(|i| format!("line {i}\n")).collect::<String>();
        repo.commit("code", &original);
        repo.commit("Cargo.lock", &original);
        repo.git(&["switch", "main"]);
        repo.git(&["merge", "--ff-only", "pr"]);
        repo.git(&["switch", "pr"]);
        let edit = original.replace("line 10", "pr");
        repo.commit("code", &edit);
        let reviewed = repo.commit("Cargo.lock", &edit);
        let far = original.replace("line 30", "main");
        let main = repo.advance_main("code", &far);
        repo.git(&["merge", "--no-edit", "main"]);
        let head = repo.git(&["rev-parse", "HEAD"]);
        let git = repo.0.path().join(".git");
        let candidates = BTreeMap::from([(reviewed.as_str(), Verdict::Clean)]);
        let global = ["Cargo.lock".into()];
        let prove = async |tip: &str| {
            same_patch(&git, &head, tip, &global, &candidates)
                .await
                .unwrap()
        };

        let safe = repo.advance_main("other", "safe");
        let proof = prove(&safe).await.unwrap();
        assert_eq!(
            proof.tree,
            repo.git(&["merge-tree", "--write-tree", "main", "pr"])
        );
        let crossed = repo.git(&[
            "commit-tree",
            "main^{tree}",
            "-p",
            &safe,
            "-p",
            &reviewed,
            "-m",
            "cross",
        ]);
        assert_eq!(
            repo.git(&["merge-base", "--all", &head, &crossed])
                .lines()
                .count(),
            2
        );
        assert!(prove(&crossed).await.is_none());

        let context = repo.advance_main("code", &far.replace("line 12", "near"));
        repo.git(&["merge-tree", "--write-tree", "main", "pr"]);
        assert!(prove(&context).await.is_none());
        repo.advance_main("code", &far);
        let lock = repo.advance_main("Cargo.lock", &far);
        let shared = same_patch(&git, &head, &lock, &[], &candidates)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(shared.shared, "Cargo.lock,code");
        assert!(prove(&lock).await.is_none());
        assert!(prove(&main).await.is_some());
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn same_patch_refuses_main_global_path_even_when_unshared() {
        let original = (1..=40).map(|i| format!("line {i}\n")).collect::<String>();
        let build_history = |touch_toml_in_merge: bool| {
            let repo = History::new();
            repo.commit("code", &original);
            repo.commit("Cargo.toml", "base = 1\n");
            repo.git(&["switch", "main"]);
            repo.git(&["merge", "--ff-only", "pr"]);
            repo.git(&["switch", "pr"]);
            let reviewed = repo.commit("code", &original.replace("line 10", "pr"));
            let far = original.replace("line 30", "main");
            repo.advance_main("code", &far);
            let merged_main = if touch_toml_in_merge {
                repo.advance_main("Cargo.toml", "base = 2\n")
            } else {
                repo.git(&["rev-parse", "main"])
            };
            repo.git(&["merge", "--no-edit", "main"]);
            let head = repo.git(&["rev-parse", "HEAD"]);
            let next_main = if touch_toml_in_merge {
                merged_main
            } else {
                repo.advance_main("Cargo.toml", "base = 2\n")
            };
            (repo, reviewed, head, next_main)
        };

        let global = ["Cargo.toml".into()];
        for touch_toml_in_merge in [true, false] {
            let (repo, reviewed, head, main) = build_history(touch_toml_in_merge);
            let git = repo.0.path().join(".git");
            let candidates = BTreeMap::from([(reviewed.as_str(), Verdict::Clean)]);
            let proof = same_patch(&git, &head, &main, &global, &candidates)
                .await
                .unwrap();
            assert!(
                proof.is_none(),
                "main touching global path must refuse carry (in_merge={touch_toml_in_merge})"
            );
            // Without Cargo.toml in global paths, the patch-ids match and carry succeeds.
            assert!(
                same_patch(&git, &head, &main, &[], &candidates)
                    .await
                    .unwrap()
                    .is_some(),
                "equal patch-ids must carry when global_paths is empty (in_merge={touch_toml_in_merge})"
            );
        }
    }

    #[cfg(feature = "integration-tests")]
    async fn check_carry(
        repo: &History,
        parent: &str,
        main: &str,
        files: (&str, &str),
    ) -> Option<MainMerge> {
        let head = repo.git(&["rev-parse", "HEAD"]);
        let tree = repo.git(&["rev-parse", &format!("{head}^{{tree}}")]);
        let proof = main_merge(&repo.0.path().join(".git"), "alpha", &head, main, &[], true)
            .await
            .unwrap();
        assert_eq!(
            proof.is_some(),
            crate::gate::tests::gate_carries(repo.0.path(), parent, main, &head, &tree, files)
                .await,
        );
        proof
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn land_check_compares_global_prefixes_as_git_path_bytes() {
        let repo = History::new();
        let parent = repo.commit("rule", "reviewed");
        // Construct the tree without checking the non-UTF-8 path out on the host.
        let blob = repo.git(&["rev-parse", "main:common"]);
        let input = repo.0.path().join("entries");
        let mut entries = format!("100644 blob {blob}\tcommon\0").into_bytes();
        entries.extend_from_slice(format!("100644 blob {blob}\tother-").as_bytes());
        entries.extend_from_slice(b"\xff\0");
        std::fs::write(&input, entries).unwrap();
        let tree = repo.git_with_input(
            &["mktree", "-z"],
            std::fs::File::open(input).unwrap().into(),
        );
        let main = repo.git(&["commit-tree", &tree, "-p", "main", "-m", "add file"]);
        repo.git(&["update-ref", "refs/heads/main", &main]);
        let tree = repo.git(&["merge-tree", "--write-tree", &parent, &main]);
        let head = repo.git(&[
            "commit-tree",
            &tree,
            "-p",
            &parent,
            "-p",
            &main,
            "-m",
            "merge",
        ]);
        repo.git(&["update-ref", "HEAD", &head]);
        assert_eq!(repo.carry(&[&parent]).await.as_ref(), Some(&parent));
        let git = &repo.0.path().join(".git");
        let proof = main_merge(
            git,
            RECEIPT_CARRY_REPO,
            &head,
            &main,
            &["global-".into()],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(proof.parent, parent);
        assert!(proof.signoff);
        assert!(
            main_merge(
                git,
                RECEIPT_CARRY_REPO,
                &head,
                &main,
                &["other-".into()],
                true
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn land_check_uses_the_gate_in_existing_git_scratch() {
        let repo = History::new();
        let reviewed = repo.commit("spec/rule", "rule");
        let main = repo.advance_main("shared/config", "main");
        repo.git(&["merge", "--no-edit", "main"]);
        let head = repo.git(&["rev-parse", "HEAD"]);
        let git = &repo.0.path().join(".git");
        let files = ("spec/rule", "shared/config");
        let proof = check_carry(&repo, &reviewed, &main, files).await.unwrap();
        assert_eq!(proof.parent, reviewed);
        assert!(proof.signoff);
        // Disjoint paths alone are insufficient if the merge included an edit.
        std::fs::write(repo.0.path().join("common"), "changed").unwrap();
        repo.git(&["commit", "--amend", "--no-edit", "-a"]);
        assert!(check_carry(&repo, &reviewed, &main, files).await.is_none());
        assert!(
            main_merge(git, "alpha", &head, &main, &["shared/".into()], true)
                .await
                .unwrap()
                .is_none()
        );
        let next = repo.advance_main("more", "later");
        assert!(
            main_merge(git, "alpha", &head, &next, &[], true)
                .await
                .unwrap()
                .is_none()
        );
        let edit = repo.commit("code", "added");
        assert!(
            main_merge(git, "alpha", &edit, &main, &[], true)
                .await
                .unwrap()
                .is_none()
        );

        // Even a clean automatic merge can share a document.
        let repo = History::new();
        let file = "docs/rule.md";
        repo.commit(file, "one\na\nb\nc\nd\nlast\n");
        repo.git(&["switch", "main"]);
        repo.git(&["merge", "--ff-only", "pr"]);
        repo.git(&["switch", "pr"]);
        let parent = repo.commit(file, "pr\na\nb\nc\nd\nlast\n");
        let main = repo.advance_main(file, "one\na\nb\nc\nd\nmain\n");
        repo.git(&["merge", "--no-edit", "main"]);
        assert!(
            check_carry(&repo, &parent, &main, (file, file))
                .await
                .is_none()
        );

        for file in ["docs/rule.md", "code.rs"] {
            let repo = History::new();
            let parent = repo.commit(file, "pr");
            let main = repo.advance_main(file, "main");
            repo.git(&["merge", "--no-edit", "-Xours", "main"]);
            let head = repo.git(&["rev-parse", "HEAD"]);
            let git = &repo.0.path().join(".git");
            assert!(
                check_carry(&repo, &parent, &main, (file, file))
                    .await
                    .is_none()
            );
            let proof = main_merge(git, RECEIPT_CARRY_REPO, &head, &main, &[], true)
                .await
                .unwrap();
            assert_eq!(proof.is_some(), repo.carry(&[&parent]).await.is_some());
            assert_eq!(proof.is_some(), file == "docs/rule.md");
            assert!(!proof.is_some_and(|m| m.signoff));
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
    async fn signoff_rejects_clean_merges_that_change_an_approved_file() {
        let repo = History::new();
        repo.advance_main("guide.md", "first\nsecond\nthird\nfourth\nfifth\n");
        repo.git(&["merge", "--ff-only", "main"]);
        let signed = repo.commit("guide.md", "pr\nsecond\nthird\nfourth\nfifth\n");
        let main = repo.advance_main("guide.md", "first\nsecond\nthird\nfourth\nmain\n");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        assert_eq!(
            repo.carry(&[&signed]).await.as_deref(),
            Some(signed.as_str())
        );
        assert_eq!(
            from_remote(
                repo.0.path().to_str().unwrap(),
                &repo.git(&["rev-parse", "HEAD"]),
                &[&main],
                &BTreeMap::from([(signed.as_str(), Verdict::Clean)]),
                None,
                Policy::Signoff,
            )
            .await
            .unwrap(),
            None
        );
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
    async fn landing_merge_uses_both_provider_lists_even_with_complete_scratch_history() {
        use serde_json::json;
        let repo = History::new();
        let parent = repo.commit("change.rs", "reviewed");
        let main = repo.advance_main("other.rs", "disjoint");
        repo.git(&["merge", "--no-edit", "main"]);
        let head = repo.git(&["rev-parse", "HEAD"]);
        let git = repo.0.path().join(".git");
        let settings = crate::testutil::settings();
        let edit = json!({"filename": "change.rs", "status": "modified"});
        let renamed =
            json!({"filename": "other.rs", "status": "renamed", "previous_filename": "change.rs"});
        let capped: Vec<_> = (0..300)
            .map(|i| json!({"filename": format!("docs/{i}"), "status": "added"}))
            .collect();
        for (mine, theirs, expected) in [
            (
                vec![edit.clone()],
                vec![json!({"filename": "other.rs"})],
                true,
            ),
            (vec![edit.clone()], capped.clone(), false),
            (capped, vec![edit.clone()], false),
            (vec![edit.clone()], vec![renamed.clone()], false),
            (vec![renamed], vec![edit], false),
        ] {
            let gh = crate::gate::tests::fake();
            gh.rules.lock().unwrap().clear();
            let gh = gh
                .on(
                    &format!("compare/{main}...{parent}"),
                    &json!({"files":mine}).to_string(),
                )
                .on(
                    &format!("compare/{parent}...{main}"),
                    &json!({"files":theirs}).to_string(),
                );
            let forge = crate::forge::for_repo(&gh, &settings, "alpha").unwrap();
            let merge = landing_merge(
                (&forge, &Default::default()),
                &git,
                "alpha",
                &head,
                &main,
                &[],
                false,
            )
            .await
            .unwrap();
            assert_eq!(merge.is_some(), expected);
        }
    }

    #[tokio::test]
    async fn empty_commit_is_neither_a_merge_nor_a_regeneration() {
        let repo = History::new();
        let reviewed = repo.commit("change.rs", "reviewed");
        repo.git(&["commit", "--allow-empty", "-m", "empty"]);
        let head = repo.git(&["rev-parse", "HEAD"]);
        let main = repo.git(&["rev-parse", "main"]);
        let candidates = BTreeMap::from([(reviewed.as_str(), Verdict::Clean)]);
        for paths in [vec![], vec!["generated.txt".into()]] {
            assert!(
                review_in(
                    &repo.0.path().join(".git"),
                    &head,
                    &main,
                    &candidates,
                    &[],
                    &paths
                )
                .await
                .unwrap()
                .is_none()
            );
        }
        assert!(
            repo.carry_declared(&[&reviewed], &["generated.txt"])
                .await
                .is_none()
        );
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

    /// hgl-ai#606 (r6): Git merges these without a conflict, yet main's change of the unit
    /// on another line changes what the reviewed line means.
    #[tokio::test]
    async fn a_clean_merge_into_a_file_the_pr_changed_does_not_carry() {
        let lines = |first: &str, last: &str| format!("{first}\nb\nc\nd\ne\nf\n{last}\n");
        let repo = History::new();
        repo.advance_main("delay.rs", &lines("delay = 0ms", "unit = ms"));
        repo.git(&["merge", "--ff-only", "main"]);
        let reviewed = repo.commit("delay.rs", &lines("delay = 2ms", "unit = ms"));
        repo.advance_main("delay.rs", &lines("delay = 0ms", "unit = s"));
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        // No conflict: the reviewed 2 ms became 2 s.
        assert_eq!(
            repo.git(&["show", "HEAD:delay.rs"]),
            lines("delay = 2ms", "unit = s").trim_end()
        );
        assert_eq!(repo.carry(&[&reviewed]).await, None);

        // A version bump in files the pull request did not change is the control.
        let repo = History::new();
        let reviewed = repo.commit("delay.rs", &lines("delay = 2ms", "unit = ms"));
        repo.advance_main("Cargo.toml", "version = 2\n");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        assert_eq!(
            repo.carry(&[&reviewed]).await.as_deref(),
            Some(reviewed.as_str())
        );
    }

    #[tokio::test]
    async fn each_merge_uses_its_first_parents_tracked_attributes() {
        let repo = History::new();
        repo.advance_main("guide.md", "base\n");
        repo.git(&["merge", "--ff-only", "main"]);
        repo.advance_main(".gitattributes", "guide.md merge=union\n");
        repo.git(&["merge", "--ff-only", "main"]);
        // Documentation may overlap main's changes and still carry; code may not.
        let reviewed = repo.commit("guide.md", "pr version\n");
        repo.advance_main("guide.md", "main version\n");
        // This update merges cleanly with the first parent's union driver. It changes the
        // attributes for later merges to use the text driver.
        repo.advance_main(".gitattributes", "guide.md merge=text\n");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        repo.advance_main("main", "further advance");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);

        assert_eq!(
            repo.carry(&[&reviewed]).await.as_deref(),
            Some(reviewed.as_str())
        );
    }

    const MAP: &str = "tests/rule-map.json";

    /// hgl-ai#1750: reviewed, then a merge of main and a commit that regenerates the map.
    #[tokio::test]
    async fn declared_generated_files_carry_over_a_merge_and_a_regenerating_commit() {
        let repo = History::new();
        let reviewed = repo.commit(MAP, "reviewed map");
        repo.advance_main("ordinary.rs", "main code");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        // Without a declaration the regenerating commit is an unreviewed change.
        repo.commit(MAP, "regenerated map");
        assert_eq!(repo.carry(&[&reviewed]).await, None);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[MAP]).await,
            Some((reviewed.clone(), vec![MAP.to_string()]))
        );
        // Another file declared does not cover this one.
        assert_eq!(
            repo.carry_declared(&[&reviewed], &["other.json"]).await,
            None
        );

        // The regeneration inside the merge commit itself.
        let repo = History::new();
        let reviewed = repo.commit(MAP, "reviewed map");
        repo.advance_main("ordinary.rs", "main code");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        std::fs::write(repo.0.path().join(MAP), "regenerated in the merge").unwrap();
        repo.git(&["commit", "-a", "--amend", "--no-edit"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[MAP]).await,
            Some((reviewed.clone(), vec![MAP.to_string()]))
        );

        // A commit of generated files alone on the reviewed head, with no merge.
        let repo = History::new();
        let reviewed = repo.commit("code.rs", "reviewed");
        repo.commit(MAP, "regenerated map");
        assert_eq!(repo.carry(&[&reviewed]).await, None);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[MAP]).await,
            Some((reviewed.clone(), vec![MAP.to_string()]))
        );
    }

    /// A difference in any other file never carries by this rule.
    #[tokio::test]
    async fn a_difference_in_another_file_does_not_carry_with_the_generated_files() {
        // A regenerating commit that also changes one line of source.
        let repo = History::new();
        let reviewed = repo.commit("code.rs", "reviewed");
        std::fs::create_dir_all(repo.0.path().join("tests")).unwrap();
        std::fs::write(repo.0.path().join(MAP), "regenerated").unwrap();
        std::fs::write(repo.0.path().join("code.rs"), "one more line").unwrap();
        repo.git(&["add", "."]);
        repo.git(&["commit", "-m", "regenerate and change"]);
        assert_eq!(repo.carry_declared(&[&reviewed], &[MAP]).await, None);

        // The same after a merge of main; the source change is a commit of its own.
        let repo = History::new();
        let reviewed = repo.commit(MAP, "reviewed map");
        repo.advance_main("ordinary.rs", "main code");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        repo.commit(MAP, "regenerated map");
        repo.commit("code.rs", "unreviewed");
        assert_eq!(repo.carry_declared(&[&reviewed], &[MAP]).await, None);

        // A source edit inside the merge commit.
        let repo = History::new();
        let reviewed = repo.commit(MAP, "reviewed map");
        repo.advance_main("ordinary.rs", "main code");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        std::fs::write(repo.0.path().join(MAP), "regenerated").unwrap();
        std::fs::write(repo.0.path().join("ordinary.rs"), "edited in the merge").unwrap();
        repo.git(&["commit", "-a", "--amend", "--no-edit"]);
        assert_eq!(repo.carry_declared(&[&reviewed], &[MAP]).await, None);
    }

    /// hgl-ai#606 stays for every other file: main changed a file the pull request changed.
    #[tokio::test]
    async fn main_changing_a_file_the_pr_changed_still_needs_a_review() {
        let lines = |first: &str, last: &str| format!("{first}\nb\nc\nd\ne\nf\n{last}\n");
        let repo = History::new();
        repo.advance_main("delay.rs", &lines("delay = 0ms", "unit = ms"));
        repo.git(&["merge", "--ff-only", "main"]);
        let reviewed = repo.commit("delay.rs", &lines("delay = 2ms", "unit = ms"));
        repo.advance_main("delay.rs", &lines("delay = 0ms", "unit = s"));
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        repo.commit(MAP, "regenerated map");
        assert_eq!(repo.carry_declared(&[&reviewed], &[MAP]).await, None);
    }

    /// Both sides regenerated the file: its conflict, resolved on the branch, carries.
    #[tokio::test]
    async fn a_generated_file_conflict_resolved_on_the_branch_carries_once_declared() {
        let repo = History::new();
        repo.commit(MAP, "base");
        repo.git(&["switch", "main"]);
        repo.commit(MAP, "base");
        repo.git(&["switch", "pr"]);
        let reviewed = repo.commit(MAP, "pr");
        repo.advance_main(MAP, "main");
        repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", "main"]);
        assert_eq!(repo.carry(&[&reviewed]).await, None);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[MAP]).await,
            Some((reviewed, vec![MAP.to_string()]))
        );
    }

    /// A chain that would carry without the declaration relies on none, so it needs no check.
    #[tokio::test]
    async fn a_chain_that_needs_no_declaration_names_no_generated_file() {
        let repo = History::new();
        let reviewed = repo.commit("guide.md", "reviewed");
        repo.advance_main("ordinary.rs", "main code");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[MAP]).await,
            Some((reviewed, Vec::new()))
        );
    }

    /// A findings receipt does not carry, with or without a declaration.
    #[tokio::test]
    async fn a_findings_receipt_does_not_carry_over_generated_files() {
        let repo = History::new();
        let reviewed = repo.commit(MAP, "reviewed map");
        repo.commit(MAP, "regenerated map");
        let chain = from_remote_declared(
            repo.0.path().to_str().unwrap(),
            &repo.git(&["rev-parse", "HEAD"]),
            &[&repo.git(&["rev-parse", "main"])],
            &BTreeMap::from([(reviewed.as_str(), Verdict::Findings)]),
            None,
            Policy::Review(&[]),
            &[MAP.to_string()],
        )
        .await
        .unwrap();
        assert!(chain.is_none());
    }

    /// A signoff never carries by a declaration.
    #[tokio::test]
    async fn a_signoff_does_not_carry_over_generated_files() {
        let repo = History::new();
        let signed = repo.commit(MAP, "signed");
        repo.commit(MAP, "regenerated map");
        let chain = from_remote_declared(
            repo.0.path().to_str().unwrap(),
            &repo.git(&["rev-parse", "HEAD"]),
            &[&repo.git(&["rev-parse", "main"])],
            &BTreeMap::from([(signed.as_str(), Verdict::Clean)]),
            None,
            Policy::Signoff,
            &[MAP.to_string()],
        )
        .await
        .unwrap();
        assert!(chain.is_none());
    }

    /// hgl-ai#606 for a head that merges nothing: main changed another line of a file the
    /// reviewed change touched, and a commit of the declared map alone sits on top.
    #[tokio::test]
    async fn a_generated_only_head_is_checked_against_main_as_a_merge_is() {
        let lines = |first: &str, last: &str| format!("{first}\nb\nc\nd\ne\nf\n{last}\n");
        let repo = History::new();
        repo.advance_main("delay.rs", &lines("delay = 0ms", "unit = ms"));
        repo.git(&["merge", "--ff-only", "main"]);
        let reviewed = repo.commit("delay.rs", &lines("delay = 2ms", "unit = ms"));
        repo.commit(MAP, "regenerated map");
        repo.advance_main("delay.rs", &lines("delay = 0ms", "unit = s"));
        assert_eq!(repo.carry_declared(&[&reviewed], &[MAP]).await, None);

        // The control: main moved in a file the pull request did not change.
        let repo = History::new();
        let reviewed = repo.commit("delay.rs", &lines("delay = 2ms", "unit = ms"));
        repo.commit(MAP, "regenerated map");
        repo.advance_main("Cargo.toml", "version = 2\n");
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[MAP]).await,
            Some((reviewed, vec![MAP.to_string()]))
        );
    }

    /// A declared documentation file is no documentation merge's conflict: a commit that
    /// changes it, or a merge that edits it, relies on the declared step.
    #[tokio::test]
    async fn declared_generated_documentation_relies_on_its_step() {
        const DOC: &str = "map.md";
        let repo = History::new();
        let reviewed = repo.commit("code.rs", "reviewed");
        repo.commit(DOC, "regenerated");
        assert_eq!(repo.carry(&[&reviewed]).await, None);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[DOC]).await,
            Some((reviewed, vec![DOC.to_string()]))
        );

        let repo = History::new();
        let reviewed = repo.commit(DOC, "reviewed");
        repo.advance_main("ordinary.rs", "main code");
        repo.git(&["merge", "--no-ff", "--no-edit", "main"]);
        std::fs::write(repo.0.path().join(DOC), "edited in the merge").unwrap();
        repo.git(&["commit", "-a", "--amend", "--no-edit"]);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[DOC]).await,
            Some((reviewed, vec![DOC.to_string()]))
        );

        // A documentation conflict is still the documentation rule's.
        let repo = History::new();
        repo.commit(DOC, "base");
        repo.git(&["switch", "main"]);
        repo.commit(DOC, "base");
        repo.git(&["switch", "pr"]);
        let reviewed = repo.commit(DOC, "pr");
        repo.advance_main(DOC, "main");
        repo.git(&["merge", "--no-ff", "--no-edit", "-Xours", "main"]);
        assert_eq!(
            repo.carry_declared(&[&reviewed], &[DOC]).await,
            Some((reviewed, Vec::new()))
        );
    }
}
