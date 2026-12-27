//! Shared read-only Git facts for landing, projection and conflict checks.
pub(crate) use crate::forge::git::{GitRead, run, run_as, success};
use crate::{Error, Result};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prediction {
    Contained,
    Clean(String),
    Conflict(Vec<String>),
}

pub(crate) async fn fetch_commits(
    url: &str,
    shas: &[&str],
    token: Option<&str>,
) -> Result<tempfile::TempDir> {
    fetch_commits_as(url, shas, GitRead::Github(token)).await
}

pub(crate) async fn fetch_commits_as(
    url: &str,
    shas: &[&str],
    auth: GitRead<'_>,
) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir().map_err(crate::io_err("create Git scratch"))?;
    success(
        dir.path(),
        &[
            "init",
            "--bare",
            "--quiet",
            "--template=",
            "--object-format=sha1",
        ],
        None,
    )
    .await?;
    fetch_into(dir.path(), url, shas, &[], auth).await?;
    Ok(dir)
}

/// Fetch `shas` into the scratch repository at `path`. `have` names commits it holds, and
/// only what they lack is sent. Each commit gets a ref, since Git writes the commit graph
/// for refs only: with it `--topo-order` walks a range right whatever the dates (#6227).
pub(crate) async fn fetch_into(
    path: &Path,
    url: &str,
    shas: &[&str],
    have: &[&str],
    auth: GitRead<'_>,
) -> Result<()> {
    for sha in shas.iter().chain(have) {
        hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    }
    let tips: Vec<_> = have
        .iter()
        .map(|sha| format!("--negotiation-tip={sha}"))
        .collect();
    let refspecs: Vec<_> = shas
        .iter()
        .map(|sha| format!("{sha}:refs/hgl/{sha}"))
        .collect();
    let mut args = vec![
        "fetch",
        "--quiet",
        "--write-commit-graph",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-auto-gc",
    ];
    args.extend(tips.iter().map(String::as_str));
    args.extend(["--", url]);
    args.extend(refspecs.iter().map(String::as_str));
    if !run_as(path, None, &args, None, auth)
        .await?
        .status
        .success()
    {
        return Err(Error::Invalid("git fetch failed".into()));
    }
    Ok(())
}

pub(crate) async fn merge_tree(path: &Path, head: &str, ahead: &str) -> Result<Prediction> {
    let merged = run(
        path,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            head,
            ahead,
        ],
        Some(head),
    )
    .await?;
    let mut fields = merged.stdout.split(|&byte| byte == 0);
    match merged.status.code() {
        Some(0) => {
            let tree = std::str::from_utf8(fields.next().unwrap_or_default())
                .map_err(|_| Error::Invalid("invalid merge tree ID".into()))?;
            hgl_ai_proto::check_head(tree)
                .map_err(|_| Error::Invalid("invalid merge tree ID".into()))?;
            Ok(Prediction::Clean(tree.to_string()))
        }
        Some(1) => Ok(Prediction::Conflict(
            fields
                .skip(1)
                .take_while(|path| !path.is_empty())
                .take(16)
                .map(display_conflict_path)
                .collect(),
        )),
        _ => Err(Error::Invalid("git merge-tree failed".into())),
    }
}

pub(crate) fn display_conflict_path(path: &[u8]) -> String {
    let Ok(path) = std::str::from_utf8(path) else {
        return "[non-UTF-8 path]".into();
    };
    if path.len() > 160 || crate::precheck::sensitive(path) || crate::precheck::redact(path) != path
    {
        return "[redacted path]".into();
    }
    format!("{path:?}")
}

/// Check every supplied PR independently against the same exact main snapshot.
pub(crate) async fn conflicting_heads(
    url: &str,
    main: &str,
    heads: &[&str],
    auth: GitRead<'_>,
) -> Result<std::collections::BTreeSet<String>> {
    if heads.is_empty() {
        return Ok(Default::default());
    }
    let mut shas = vec![main];
    shas.extend_from_slice(heads);
    shas.sort_unstable();
    shas.dedup();
    let dir = fetch_commits_as(url, &shas, auth).await?;
    let mut conflicts = std::collections::BTreeSet::new();
    for head in heads {
        let output = run(
            dir.path(),
            &["merge-tree", "--write-tree", "--no-messages", head, main],
            Some(head),
        )
        .await?;
        match output.status.code() {
            Some(0) => {}
            Some(1) => {
                conflicts.insert((*head).to_owned());
            }
            _ => return Err(Error::Invalid("git merge-tree failed".into())),
        }
    }
    Ok(conflicts)
}

/// The commits of `head` not on `main` in a checkout holding both (hgl-ai#2275).
pub(crate) async fn unlanded(
    path: &Path,
    main: &str,
    head: &str,
) -> Result<std::collections::BTreeSet<String>> {
    for sha in [main, head] {
        hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    }
    let not_main = format!("^{main}");
    let args = ["rev-list", "--topo-order", head, &not_main, "--"];
    let out = run(path, &args, None).await?;
    if !out.status.success() {
        return Err(Error::Invalid("git rev-list failed".into()));
    }
    std::str::from_utf8(&out.stdout)
        .map_err(|_| Error::Invalid("git rev-list gave invalid output".into()))?
        .lines()
        .map(|sha| match hgl_ai_proto::check_head(sha) {
            Ok(()) => Ok(sha.to_owned()),
            Err(_) => Err(Error::Invalid(
                "git rev-list gave an invalid commit ID".into(),
            )),
        })
        .collect()
}

pub(crate) async fn is_ancestor(path: &Path, ancestor: &str, head: &str) -> Result<bool> {
    match run(path, &["merge-base", "--is-ancestor", ancestor, head], None)
        .await?
        .status
        .code()
    {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Invalid("git merge-base failed".into())),
    }
}

/// Fetch the two exact commits into a disposable bare repository and predict their merge.
/// Git's stderr and the remote URL are deliberately omitted from errors.
pub async fn predict(url: &str, head: &str, ahead: &str) -> Result<Prediction> {
    predict_with_token(url, head, ahead, None).await
}

pub(crate) async fn predict_with_token(
    url: &str,
    head: &str,
    ahead: &str,
    token: Option<&str>,
) -> Result<Prediction> {
    predict_position(url, head, ahead, token).await
}

/// The tree of `head` merged onto `base` (hgl-ai#600): `head`'s own tree when it already
/// contains `base`, else the clean merge's; `None` when they conflict. Merged as the
/// builder does (base checked out, head merged in): order-sensitive attributes such as
/// `merge=union` give another tree the other way round.
/// Read with `auth`: a forge's profile header, or GitHub's credential.
pub(crate) async fn merged_tree_as(
    url: &str,
    head: &str,
    base: &str,
    auth: GitRead<'_>,
) -> Result<Option<String>> {
    let dir = fetch_commits_as(url, &[head, base], auth).await?;
    merged_tree_in(dir.path(), head, base).await
}

/// As [`merged_tree_as`] in a scratch repository that has both commits.
pub(crate) async fn merged_tree_in(path: &Path, head: &str, base: &str) -> Result<Option<String>> {
    match merge_tree(path, base, head).await? {
        Prediction::Clean(tree) => Ok(Some(tree)),
        _ => Ok(None),
    }
}

/// The paths `head` merged onto `base` changes against `base`: the delta a builder's
/// prepared checkout shows against the same base, not the forge's merge-base comparison
/// (hgl-ai#2441). `None` on a conflict, where no tree lands.
pub(crate) async fn landing_paths(
    url: &str,
    head: &str,
    base: &str,
    auth: GitRead<'_>,
) -> Result<Option<Vec<String>>> {
    let dir = fetch_commits_as(url, &[head, base], auth).await?;
    landing_paths_in(dir.path(), head, base).await
}

/// As [`landing_paths`] in a scratch repository that has both commits.
pub(crate) async fn landing_paths_in(
    path: &Path,
    head: &str,
    base: &str,
) -> Result<Option<Vec<String>>> {
    let Prediction::Clean(tree) = merge_tree(path, base, head).await? else {
        return Ok(None);
    };
    let diff = run(
        path,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            base,
            &tree,
            "--",
        ],
        None,
    )
    .await?;
    if !diff.status.success() {
        return Err(Error::Invalid("git diff failed".into()));
    }
    Ok(Some(
        diff.stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect(),
    ))
}

/// A position is contained only when its exact base is an ancestor of its head.
pub(crate) async fn predict_position(
    url: &str,
    head: &str,
    ahead: &str,
    token: Option<&str>,
) -> Result<Prediction> {
    let dir = fetch_commits(url, &[head, ahead], token).await?;
    predict_in(dir.path(), head, ahead).await
}

/// As `predict_position` for a scratch repository that already has both commits.
pub(crate) async fn predict_in(path: &Path, head: &str, ahead: &str) -> Result<Prediction> {
    if is_ancestor(path, ahead, head).await? {
        return Ok(Prediction::Contained);
    }
    merge_tree(path, head, ahead).await
}

/// A scratch repository containing each fetchable head and the clean merges
/// before the next car. Only source SHAs travel to the builder.
pub(crate) struct Projection {
    dir: tempfile::TempDir,
    pub base: String,
    pub parts: Vec<String>,
}

impl Projection {
    pub async fn fetch(
        url: &str,
        main: &str,
        cars: &[(u64, String)],
        token: Option<&str>,
    ) -> Result<Self> {
        Self::fetch_as(url, main, cars, GitRead::Github(token)).await
    }

    pub(crate) async fn fetch_as(
        url: &str,
        main: &str,
        cars: &[(u64, String)],
        auth: GitRead<'_>,
    ) -> Result<Self> {
        let mut shas = vec![main];
        shas.extend(cars.iter().map(|(_, head)| head.as_str()));
        Ok(Self {
            dir: fetch_commits_as(url, &shas, auth).await?,
            base: main.into(),
            parts: Vec::new(),
        })
    }

    /// The builder merges head into base. The train makes the next synthetic
    /// commit in the opposite order, which can differ for merge=union.
    pub(crate) async fn landing_tree(&self, head: &str) -> Result<Option<String>> {
        match merge_tree(self.dir.path(), &self.base, head).await? {
            Prediction::Clean(tree) => Ok(Some(tree)),
            _ => Ok(None),
        }
    }

    pub fn url(&self) -> Result<&str> {
        self.dir
            .path()
            .to_str()
            .ok_or_else(|| crate::invalid("invalid Git scratch path"))
    }

    pub async fn advance(&mut self, head: &str) -> Result<Prediction> {
        let step = Step::take(self.dir.path(), &self.base, head).await?;
        step.apply(head, &mut self.base, &mut self.parts);
        Ok(step.prediction)
    }
}

/// `head` joining the train at a base. Synthetic commits have fixed authors and dates, so
/// the same pair always gives the same step.
#[derive(Clone)]
pub(crate) struct Step {
    pub prediction: Prediction,
    /// The synthetic commit of a clean merge.
    commit: Option<String>,
}

impl Step {
    pub(crate) async fn take(path: &Path, base: &str, head: &str) -> Result<Step> {
        if is_ancestor(path, base, head).await? {
            return Ok(Step {
                prediction: Prediction::Contained,
                commit: None,
            });
        }
        let prediction = merge_tree(path, head, base).await?;
        let mut commit = None;
        if let Prediction::Clean(tree) = &prediction {
            let made = run(
                path,
                &hgl_ai_proto::build::train_commit_args(tree, head, base),
                None,
            )
            .await?;
            if !made.status.success() {
                return Err(crate::invalid("could not create projected train commit"));
            }
            let sha = std::str::from_utf8(made.stdout.trim_ascii())
                .map_err(|_| crate::invalid("invalid projected train commit"))?;
            hgl_ai_proto::check_head(sha)?;
            commit = Some(sha.to_owned());
        }
        Ok(Step { prediction, commit })
    }

    /// Move a base and the source commits it is made of past `head`. A conflict stays.
    pub(crate) fn apply(&self, head: &str, base: &mut String, parts: &mut Vec<String>) {
        match (&self.prediction, &self.commit) {
            (Prediction::Contained, _) => {
                *base = head.into();
                parts.clear();
            }
            (_, Some(commit)) => {
                if parts.is_empty() {
                    parts.push(base.clone());
                }
                parts.push(head.to_owned());
                base.clone_from(commit);
            }
            _ => {}
        }
    }

    /// A clean step to `commit`, for a scripted projection.
    #[cfg(test)]
    pub(crate) fn clean(tree: String, commit: String) -> Step {
        Step {
            prediction: Prediction::Clean(tree),
            commit: Some(commit),
        }
    }
}

/// Scratch comparisons must stay below the same cap as the hosted reader.
pub(crate) fn below_compare_limit(count: usize) -> bool {
    count < crate::forge::github::COMPARE_FILE_LIMIT
}

/// [`skips_paths_read`], where an unread comparison skips nothing.
pub(crate) async fn skips_paths(
    url: &str,
    base: &str,
    head: &str,
    patterns: &[regex::Regex],
) -> Result<bool> {
    Ok(skips_paths_read(url, base, head, patterns).await? == Some(true))
}

/// GitHub cannot compare a scratch commit. Check both names of renames and
/// require every path to match, as for a hosted comparison. `None`: Git gave no comparison.
pub(crate) async fn skips_paths_read(
    url: &str,
    base: &str,
    head: &str,
    patterns: &[regex::Regex],
) -> Result<Option<bool>> {
    if patterns.is_empty() {
        return Ok(Some(false));
    }
    let diff = run(
        Path::new(url),
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            &format!("{base}...{head}"),
            "--",
        ],
        None,
    )
    .await?;
    if !diff.status.success() {
        return Ok(None);
    }
    let paths = diff.stdout.split(|b| *b == 0).filter(|p| !p.is_empty());
    Ok(Some(
        !diff.stdout.is_empty()
            && below_compare_limit(paths.clone().count())
            && paths.into_iter().all(|p| {
                std::str::from_utf8(p).is_ok_and(|p| patterns.iter().any(|r| r.is_match(p)))
            }),
    ))
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    use super::*;
    use crate::forge::git::{GitEndpoint, GitWorkspace};
    use crate::testutil::forgejo::git::git;

    #[tokio::test]
    async fn an_unread_path_comparison_is_not_a_nonmatch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q", "-b", "main"]);
        let commit = |file: &str| {
            std::fs::write(repo.join(file), file).unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-q", "-m", file]);
            git(repo, &["rev-parse", "HEAD"])
        };
        let base = commit("a.rs");
        let head = commit("b.txt");
        let held = repo.join(".git");
        let url = held.to_str().unwrap();
        let absent = "f".repeat(40);
        for (pattern, head, read) in [
            (r"\.txt$", &head, Some(true)),
            (r"\.md$", &head, Some(false)),
            (r"\.txt$", &absent, None),
        ] {
            let patterns = [regex::Regex::new(pattern).unwrap()];
            let found = skips_paths_read(url, &base, head, &patterns).await.unwrap();
            assert_eq!(found, read, "{pattern}");
            let skips = skips_paths(url, &base, head, &patterns).await.unwrap();
            assert_eq!(skips, read == Some(true), "{pattern}");
        }
    }

    /// Main took two merges dated 1970, then newer ones. The change stands on main as it
    /// was before them (#6227).
    #[tokio::test]
    async fn a_merge_dated_1970_hides_nothing_that_main_holds() {
        let dir = tempfile::tempdir().unwrap();
        let forge = dir.path();
        git(forge, &["init", "-q", "--bare"]);
        std::fs::write(forge.join("empty"), "").unwrap();
        let tree = git(forge, &["hash-object", "-t", "tree", "-w", "empty"]);
        let commit = |parents: &[&str], message: &str, at: i64| {
            let parents: String = parents.iter().map(|p| format!("parent {p}\n")).collect();
            let who = format!("t <t@example.invalid> {at} +0000");
            let text =
                format!("tree {tree}\n{parents}author {who}\ncommitter {who}\n\n{message}\n");
            std::fs::write(forge.join("commit"), text).unwrap();
            git(forge, &["hash-object", "-t", "commit", "-w", "commit"])
        };
        let mut old = commit(&[], "first", 1_000);
        for at in 1..20 {
            old = commit(&[&old], "before", 1_000 + at);
        }
        // What lands later began here, before the change did.
        let base = old.clone();
        for at in 20..24 {
            old = commit(&[&old], "before", 1_000 + at);
        }
        let head = commit(&[&old], "the change", 3_000);
        let mut main = old;
        for (message, at) in [
            ("train", 0),
            ("train", 0),
            ("later", 4_000),
            ("later", 4_001),
        ] {
            let side = commit(&[&base], "landed", 2_000);
            main = commit(&[&main, &side], message, at);
        }
        git(forge, &["update-ref", "refs/heads/main", &main]);
        git(forge, &["update-ref", "refs/heads/change", &head]);
        let url = forge.to_str().unwrap();

        // The stack check's list, also where the configuration turns the graph off.
        for graph in ["true", "false"] {
            let scratch = tempfile::tempdir().unwrap();
            let path = scratch.path();
            git(path, &["init", "-q", "--bare"]);
            git(path, &["config", "core.commitGraph", graph]);
            let auth = GitRead::Github(None);
            let fetched = fetch_into(path, url, &[&main, &head], &[], auth).await;
            fetched.unwrap();
            let own = unlanded(path, &main, &head).await.unwrap();
            assert_eq!(own, [head.clone()].into(), "core.commitGraph={graph}");
        }

        // The closing lines' list.
        let ws = GitWorkspace::new().await.unwrap();
        let at = GitEndpoint::unauthenticated(url);
        for name in ["main", "change"] {
            let (from, to) = (format!("refs/heads/{name}"), format!("refs/hgl/{name}"));
            ws.fetch_ref_history(&at, &from, &to).await.unwrap();
        }
        let own = ws.commit_messages(&main, &head).await.unwrap();
        assert_eq!(own, [(head, "the change".to_owned())]);
    }
}
