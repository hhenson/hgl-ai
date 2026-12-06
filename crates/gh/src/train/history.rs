//! Isolated Git history checks for train branch building.
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use crate::{Error, Result};

#[derive(Debug, PartialEq, Eq)]
pub enum Prediction {
    Contained,
    Clean(String),
    Conflict(Vec<String>),
}

/// How a Git read authenticates to its remote (hgl-ai#1220).
#[derive(Clone, Copy)]
pub(crate) enum GitRead<'a> {
    /// A GitHub remote: `gh`'s credential helper, with this token if any.
    Github(Option<&'a str>),
    /// Another forge: this `Authorization` header value for the remote's origin, carried in
    /// the environment and never through `gh`.
    Header(&'a str),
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
    for sha in shas {
        hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    }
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
    let mut args = vec![
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-auto-gc",
        "--",
        url,
    ];
    args.extend_from_slice(shas);
    if !run_as(dir.path(), None, &args, None, auth)
        .await?
        .status
        .success()
    {
        return Err(Error::Invalid("git fetch failed".into()));
    }
    Ok(dir)
}

async fn merge_tree(path: &Path, head: &str, ahead: &str) -> Result<Prediction> {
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

fn display_conflict_path(path: &[u8]) -> String {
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

/// A departed car's unlanded predecessors must not be in a new candidate's history.
pub(crate) async fn readmission_safe(
    url: &str,
    head: &str,
    main: &str,
    left: &[super::Left],
    pr: u64,
    token: Option<&str>,
) -> Result<bool> {
    Ok(readmission_block(url, head, main, left, pr, token)
        .await?
        .is_none())
}

pub(crate) async fn readmission_block(
    url: &str,
    head: &str,
    main: &str,
    left: &[super::Left],
    pr: u64,
    token: Option<&str>,
) -> Result<Option<String>> {
    let mut barriers = Vec::new();
    let mut legacy = Vec::new();
    for departure in left.iter().filter(|entry| entry.pr == pr) {
        if let Some(original) = &departure.restore_head {
            legacy.push(original.clone());
        }
        if let Some(request) = &departure.yielded
            && request.base != main
        {
            // Work on a still-live request may have merged its base after the car left.
            barriers.push(request.base.clone());
        }
        let Some(contaminated) = departure.contaminated_head.as_deref() else {
            if !departure.contaminated_ahead.is_empty() {
                return Err(Error::Invalid("missing stored train head".into()));
            }
            continue;
        };
        hgl_ai_proto::check_head(contaminated)
            .map_err(|_| Error::Invalid("invalid stored train head".into()))?;
        if departure.contaminated_ahead.is_empty() {
            barriers.push(contaminated.to_string());
        } else {
            barriers.extend(departure.contaminated_ahead.iter().cloned());
        }
    }
    if barriers.is_empty() && legacy.is_empty() {
        return Ok(None);
    }
    barriers.sort();
    barriers.dedup();
    legacy.sort();
    legacy.dedup();
    for sha in barriers
        .iter()
        .chain(&legacy)
        .map(String::as_str)
        .chain([head, main])
    {
        hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    }
    let dir = tempfile::tempdir().map_err(crate::io_err("create Git scratch"))?;
    let path = dir.path();
    success(
        path,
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
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-auto-gc",
        "--",
        url,
        head,
        main,
    ];
    success_authenticated(path, &args, None, token).await?;
    for barrier in &barriers {
        if !has_commit(path, barrier).await? {
            continue;
        }
        let in_main = run(path, &["merge-base", "--is-ancestor", barrier, main], None).await?;
        match in_main.status.code() {
            Some(0) => continue,
            Some(1) => {}
            _ => return Err(Error::Invalid("git merge-base failed".into())),
        }
        let in_head = run(path, &["merge-base", "--is-ancestor", barrier, head], None).await?;
        match in_head.status.code() {
            Some(0) => return Ok(Some(barrier.clone())),
            Some(1) => {}
            _ => return Err(Error::Invalid("git merge-base failed".into())),
        }
    }
    // Older snapshots saved only the original head. Permit forward work or a
    // rebase onto main, but reject merges from anything outside that baseline.
    for original in &legacy {
        let original_exists = has_commit(path, original).await?;
        if !(original_exists && is_ancestor(path, original, head).await?)
            && !is_ancestor(path, main, head).await?
        {
            return Ok(Some(original.clone()));
        }
        let mut args = vec!["rev-list", "--parents", head, "--not", main];
        if original_exists {
            args.push(original);
        }
        let history = run(path, &args, None).await?;
        if !history.status.success() {
            return Err(Error::Invalid("git history check failed".into()));
        }
        let history = String::from_utf8(history.stdout)
            .map_err(|_| Error::Invalid("invalid Git history".into()))?;
        for line in history.lines() {
            for parent in line.split_whitespace().skip(2) {
                hgl_ai_proto::check_head(parent)
                    .map_err(|_| Error::Invalid("invalid Git history".into()))?;
                if !is_ancestor(path, parent, main).await?
                    && !(original_exists && is_ancestor(path, parent, original).await?)
                {
                    return Ok(Some(parent.to_string()));
                }
            }
        }
    }
    Ok(None)
}

async fn has_commit(path: &Path, sha: &str) -> Result<bool> {
    let commit = format!("{sha}^{{commit}}");
    match run(path, &["cat-file", "-e", &commit], None)
        .await?
        .status
        .code()
    {
        Some(0) => Ok(true),
        Some(1 | 128) => Ok(false),
        _ => Err(Error::Invalid("git cat-file failed".into())),
    }
}

async fn is_ancestor(path: &Path, ancestor: &str, head: &str) -> Result<bool> {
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
pub(crate) async fn merged_tree(
    url: &str,
    head: &str,
    base: &str,
    token: Option<&str>,
) -> Result<Option<String>> {
    let dir = fetch_commits(url, &[head, base], token).await?;
    match merge_tree(dir.path(), base, head).await? {
        Prediction::Clean(tree) => Ok(Some(tree)),
        _ => Ok(None),
    }
}

/// A position is contained only when its exact base is an ancestor of its head.
pub(super) async fn predict_position(
    url: &str,
    head: &str,
    ahead: &str,
    token: Option<&str>,
) -> Result<Prediction> {
    let dir = fetch_commits(url, &[head, ahead], token).await?;
    let path = dir.path();
    let ancestor = run(path, &["merge-base", "--is-ancestor", ahead, head], None).await?;
    match ancestor.status.code() {
        Some(0) => return Ok(Prediction::Contained),
        Some(1) => (),
        _ => return Err(Error::Invalid("git merge-base failed".into())),
    }
    merge_tree(path, head, ahead).await
}

/// Read the exact remote branch head without relying on the PR cache.
pub(crate) async fn branch_head(
    url: &str,
    branch: &str,
    token: Option<&str>,
) -> Result<Option<String>> {
    hgl_ai_proto::build::check_base(branch)
        .map_err(|_| Error::Invalid("invalid branch name".into()))?;
    let dir = tempfile::tempdir().map_err(crate::io_err("create Git scratch"))?;
    let path = dir.path();
    success(
        path,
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
    let target = format!("refs/heads/{branch}");
    let output = run_authenticated(
        path,
        &["ls-remote", "--heads", "--", url, &target],
        None,
        token,
    )
    .await?;
    if !output.status.success() {
        return Err(Error::Invalid("git ls-remote failed".into()));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Error::Invalid("invalid remote branch response".into()))?;
    let mut lines = text.lines();
    let Some(line) = lines.next() else {
        return Ok(None);
    };
    let Some((sha, name)) = line.split_once('\t') else {
        return Err(Error::Invalid("invalid remote branch response".into()));
    };
    if name != target || lines.next().is_some() || hgl_ai_proto::check_head(sha).is_err() {
        return Err(Error::Invalid("invalid remote branch response".into()));
    }
    Ok(Some(sha.to_string()))
}

/// Predict a whole ordered train in one scratch repository. Clean merges become
/// synthetic commits so the next car is merged against the complete predicted history.
pub async fn predict_chain(
    url: &str,
    main: &str,
    cars: &[(u64, String)],
) -> Result<Vec<(u64, Prediction)>> {
    predict_chain_with_token(url, main, cars, None).await
}

pub(super) async fn predict_chain_with_token(
    url: &str,
    main: &str,
    cars: &[(u64, String)],
    token: Option<&str>,
) -> Result<Vec<(u64, Prediction)>> {
    let mut project = Projection::fetch(url, main, cars, token).await?;
    let mut output = Vec::new();
    for (pr, head) in cars {
        let prediction = project.advance(head).await?;
        let conflict = matches!(prediction, Prediction::Conflict(_));
        output.push((*pr, prediction));
        if conflict {
            break;
        }
    }
    Ok(output)
}

/// A scratch repository containing each fetchable head and the clean merges
/// before the next car. Only source SHAs travel to the builder.
pub(super) struct Projection {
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
        let mut shas = vec![main];
        shas.extend(cars.iter().map(|(_, head)| head.as_str()));
        Ok(Self {
            dir: fetch_commits(url, &shas, token).await?,
            base: main.into(),
            parts: Vec::new(),
        })
    }

    pub fn url(&self) -> Result<&str> {
        self.dir
            .path()
            .to_str()
            .ok_or_else(|| crate::invalid("invalid Git scratch path"))
    }

    pub async fn advance(&mut self, head: &str) -> Result<Prediction> {
        let path = self.dir.path();
        if is_ancestor(path, &self.base, head).await? {
            self.base = head.into();
            self.parts.clear();
            return Ok(Prediction::Contained);
        }
        let prediction = merge_tree(path, head, &self.base).await?;
        if let Prediction::Clean(tree) = &prediction {
            let commit = run(
                path,
                &hgl_ai_proto::build::train_commit_args(tree, head, &self.base),
                None,
            )
            .await?;
            if !commit.status.success() {
                return Err(crate::invalid("could not create projected train commit"));
            }
            let sha = std::str::from_utf8(commit.stdout.trim_ascii())
                .map_err(|_| crate::invalid("invalid projected train commit"))?;
            hgl_ai_proto::check_head(sha)?;
            if self.parts.is_empty() {
                self.parts.push(self.base.clone());
            }
            self.parts.push(head.to_owned());
            self.base = sha.into();
        }
        Ok(prediction)
    }
}

/// GitHub cannot compare a scratch commit. Check both names of renames and
/// require every path to match, as for a hosted comparison.
pub(crate) async fn skips_paths(
    url: &str,
    base: &str,
    head: &str,
    patterns: &[regex::Regex],
) -> Result<bool> {
    if patterns.is_empty() {
        return Ok(false);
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
    let paths = diff.stdout.split(|b| *b == 0).filter(|p| !p.is_empty());
    Ok(diff.status.success()
        && !diff.stdout.is_empty()
        && paths.clone().count() < crate::forge::github::COMPARE_FILE_LIMIT
        && paths
            .into_iter()
            .all(|p| std::str::from_utf8(p).is_ok_and(|p| patterns.iter().any(|r| r.is_match(p)))))
}

/// A merge-only author response retains own, contains the requested predecessor,
/// and introduces no non-merge commits outside that predecessor's history.
pub async fn author_merge_valid(
    url: &str,
    own: &str,
    from: &str,
    head: &str,
    ahead: &str,
) -> Result<bool> {
    author_merge_valid_with_token(url, own, from, head, ahead, None).await
}

pub(super) async fn author_merge_valid_with_token(
    url: &str,
    own: &str,
    from: &str,
    head: &str,
    ahead: &str,
    token: Option<&str>,
) -> Result<bool> {
    for sha in [own, from, head, ahead] {
        hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    }
    let dir = tempfile::tempdir().map_err(crate::io_err("create Git scratch"))?;
    let path = dir.path();
    success(
        path,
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
    success_authenticated(
        path,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-gc",
            "--",
            url,
            own,
            from,
            head,
            ahead,
        ],
        None,
        token,
    )
    .await?;
    for parent in [own, from, ahead] {
        match run(path, &["merge-base", "--is-ancestor", parent, head], None)
            .await?
            .status
            .code()
        {
            Some(0) => (),
            Some(1) => return Ok(false),
            _ => return Err(Error::Invalid("git merge-base failed".into())),
        }
    }
    // Follow the branch's first-parent lineage; every new commit must be a
    // merge of a commit already reachable from the requested predecessor.
    let lineage = run(
        path,
        &["rev-list", "--first-parent", "--parents", head, "--"],
        None,
    )
    .await?;
    if !lineage.status.success() {
        return Err(Error::Invalid("git rev-list failed".into()));
    }
    let lineage = String::from_utf8(lineage.stdout)
        .map_err(|_| Error::Invalid("git rev-list gave invalid output".into()))?;
    let mut found_from = false;
    let mut found_own = false;
    for line in lineage.lines() {
        let parts: Vec<_> = line.split_whitespace().collect();
        if parts.first() == Some(&from) {
            found_from = true;
        }
        if parts.first() == Some(&own) {
            found_own = true;
        }
        if !found_from {
            if parts.len() != 3 || parts[1] == parts[2] {
                return Ok(false);
            }
            match run(
                path,
                &["merge-base", "--is-ancestor", parts[2], ahead],
                None,
            )
            .await?
            .status
            .code()
            {
                Some(0) => (),
                Some(1) => return Ok(false),
                _ => return Err(Error::Invalid("git merge-base failed".into())),
            }
        }
    }
    if !found_from || !found_own {
        return Ok(false);
    }
    let range = format!("{own}..{head}");
    let exclude = format!("^{ahead}");
    let out = run(
        path,
        &["rev-list", "--no-merges", &range, &exclude, "--"],
        None,
    )
    .await?;
    if !out.status.success() {
        return Err(Error::Invalid("git rev-list failed".into()));
    }
    Ok(out.stdout.iter().all(u8::is_ascii_whitespace))
}

/// Verify that the first-parent chain from own to head consists exactly of recorded
/// train merges. An author's merge, an unrecorded merge, or an ordinary commit refuses
/// reset, even if its tree is identical to a train merge.
pub async fn reset_proven(
    url: &str,
    own: &str,
    head: &str,
    merges: &[super::ToolMerge],
) -> Result<bool> {
    reset_proven_with_token(url, own, head, merges, None).await
}

/// Classified, safe reason a `git push` failed (hgl-ai#762). Never contains
/// untrusted remote bodies, branch names, URLs, or Git stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushFailure {
    /// `--force-with-lease` rejected because the remote branch moved.
    LeaseMismatch,
    /// GitHub refused an update touching `.github/workflows/` without `workflow` scope.
    WorkflowScope,
    /// Remote refused push due to missing write permission (HTTP 403 / denied).
    NoPushAccess,
    /// Missing credentials or authentication failure (HTTP 401 / terminal prompts disabled).
    AuthFailed,
    /// Branch protection, repository ruleset, or remote hook declined the push.
    ProtectedBranch,
    /// Remote repository or ref was not found (HTTP 404).
    RepoNotFound,
    /// Remote rate limited the push (HTTP 429).
    RateLimited,
    /// Network or remote server error (DNS, connection failure, HTTP 5xx).
    RemoteUnavailable,
    /// `git push` exceeded its timeout.
    TimedOut,
    /// Could not spawn `git push`.
    SpawnFailed,
    /// Remote rejected the ref update for another reason.
    RemoteRejected,
    /// Any other `git push` failure.
    PushFailed,
}

impl PushFailure {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::LeaseMismatch => "lease mismatch",
            Self::WorkflowScope => "workflow scope required",
            Self::NoPushAccess => "no push access",
            Self::AuthFailed => "authentication failed",
            Self::ProtectedBranch => "protected branch or ruleset",
            Self::RepoNotFound => "repository not found",
            Self::RateLimited => "rate limited",
            Self::RemoteUnavailable => "remote unreachable or server error",
            Self::TimedOut => "git push timed out",
            Self::SpawnFailed => "could not run git push",
            Self::RemoteRejected => "refused by remote",
            Self::PushFailed => "git push failed",
        }
    }
}

pub(crate) fn classify_push_stderr(stderr: &[u8]) -> PushFailure {
    let lower =
        String::from_utf8_lossy(&stderr[..stderr.len().min(16 * 1024)]).to_ascii_lowercase();
    if lower.contains("(stale info)")
        || lower.contains("stale info")
        || lower.contains("(fetch first)")
        || lower.contains("(non-fast-forward)")
    {
        return PushFailure::LeaseMismatch;
    }
    if lower.contains("workflow")
        && (lower.contains("refusing to allow")
            || lower.contains("without `workflow` scope")
            || lower.contains("without `workflows` permission")
            || lower.contains("workflow scope"))
    {
        return PushFailure::WorkflowScope;
    }
    if lower.contains("protected branch")
        || lower.contains("gh006")
        || lower.contains("gh013")
        || lower.contains("repository rule")
        || lower.contains("cannot force-push")
        || lower.contains("cannot force push")
    {
        return PushFailure::ProtectedBranch;
    }
    if lower.contains("terminal prompts disabled")
        || lower.contains("could not read username")
        || lower.contains("could not read password")
        || lower.contains("authentication failed")
        || lower.contains("invalid username or")
        || lower.contains("permission denied (publickey)")
        || lower.contains("returned error: 401")
    {
        return PushFailure::AuthFailed;
    }
    if lower.contains("returned error: 403")
        || lower.contains("write access to repository not granted")
        || lower.contains("resource not accessible by")
        || (lower.contains("permission to ") && lower.contains("denied"))
        || (lower.contains("unable to access") && lower.contains("403"))
    {
        return PushFailure::NoPushAccess;
    }
    if lower.contains("repository not found") || lower.contains("returned error: 404") {
        return PushFailure::RepoNotFound;
    }
    if lower.contains("returned error: 429") || lower.contains("rate limit") {
        return PushFailure::RateLimited;
    }
    if lower.contains("could not resolve host")
        || lower.contains("failed to connect")
        || lower.contains("connection timed out")
        || lower.contains("connection reset")
        || lower.contains("returned error: 50")
    {
        return PushFailure::RemoteUnavailable;
    }
    if lower.contains("hook declined") {
        return PushFailure::ProtectedBranch;
    }
    if lower.contains("[remote rejected]") || lower.contains("[rejected]") {
        return PushFailure::RemoteRejected;
    }
    PushFailure::PushFailed
}

fn is_github_https(url: &str) -> bool {
    url.starts_with("https://github.com/")
}

fn configure_git_auth(
    cmd: &mut tokio::process::Command,
    remote_url: Option<&str>,
    use_gh_helper: bool,
    token: Option<&str>,
) {
    if let Some(token) = token {
        cmd.env_remove("GH_TOKEN")
            .env_remove("GH_ENTERPRISE_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GITHUB_ENTERPRISE_TOKEN");
        let is_public_github = remote_url
            .and_then(crate::exec::url_host)
            .is_none_or(|h| h.eq_ignore_ascii_case(crate::exec::GITHUB_HOST));
        if is_public_github {
            cmd.env("GH_TOKEN", token);
        } else {
            cmd.env("GH_ENTERPRISE_TOKEN", token);
        }
        cmd.args([
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
        ]);
    } else if use_gh_helper {
        cmd.args([
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
        ]);
    }
}

pub(super) async fn fetch_and_prove_reset(
    url: &str,
    own: &str,
    head: &str,
    merges: &[super::ToolMerge],
    token: Option<&str>,
) -> Result<Option<tempfile::TempDir>> {
    for sha in [own, head] {
        hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    }
    for m in merges {
        for sha in [&m.from, &m.ahead, &m.head] {
            hgl_ai_proto::check_head(sha)
                .map_err(|_| Error::Invalid("invalid commit ID".into()))?;
        }
    }
    let dir = tempfile::tempdir().map_err(crate::io_err("create Git scratch"))?;
    let path = dir.path();
    success(
        path,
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
    success_authenticated(
        path,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-gc",
            "--",
            url,
            head,
        ],
        None,
        token,
    )
    .await?;
    let mut current = own;
    for m in merges {
        if m.from != current {
            return Ok(None);
        }
        let output = run(
            path,
            &["show", "-s", "--no-notes", "--format=%P", &m.head, "--"],
            None,
        )
        .await?;
        if !output.status.success() {
            return Ok(None);
        }
        let parents = String::from_utf8(output.stdout)
            .map_err(|_| Error::Invalid("git show gave invalid output".into()))?;
        if parents.split_whitespace().collect::<Vec<_>>() != [m.from.as_str(), m.ahead.as_str()] {
            return Ok(None);
        }
        current = &m.head;
    }
    if current != head || !has_commit(path, own).await? {
        return Ok(None);
    }
    Ok(Some(dir))
}

pub(super) async fn reset_proven_with_token(
    url: &str,
    own: &str,
    head: &str,
    merges: &[super::ToolMerge],
    token: Option<&str>,
) -> Result<bool> {
    Ok(fetch_and_prove_reset(url, own, head, merges, token)
        .await?
        .is_some())
}

/// Push a previously-proven reset from the scratch repository that already fetched
/// `from` (and therefore contains `own`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn push_reset_from_dir(
    path: &Path,
    url: &str,
    branch: &str,
    from: &str,
    own: &str,
    pr: Option<u64>,
    guard: Option<(&hgl_ai_bus::Bus, &crate::lock::LandLock)>,
    token: Option<&str>,
) -> Result<()> {
    push_reset_from_dir_in(path, url, branch, from, own, pr, guard, token, &[]).await
}

/// [`push_reset_from_dir`] under `extra_env` (empty in production). Like the batch push, the
/// reset push goes only where Git really sends it to `url` ([`verified_push_target`]), and
/// with no HTTP header the host's Git configuration would add, so it is authenticated as the
/// provider's writer the caller chose and reaches the repository that writer was chosen for.
#[allow(clippy::too_many_arguments)]
pub(super) async fn push_reset_from_dir_in(
    path: &Path,
    url: &str,
    branch: &str,
    from: &str,
    own: &str,
    pr: Option<u64>,
    guard: Option<(&hgl_ai_bus::Bus, &crate::lock::LandLock)>,
    token: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<()> {
    hgl_ai_proto::build::check_base(branch)
        .map_err(|_| Error::Invalid("invalid branch name".into()))?;
    hgl_ai_proto::check_head(from).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    hgl_ai_proto::check_head(own).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let reset = verified_push_target(path, url, extra_env)
        .await
        .map_err(|_| {
            Error::Train(super::ClassifiedError {
                op: "reset",
                pr,
                reason: "push destination not verified",
            })
        })?;
    if let Some((bus, lock)) = guard {
        if super::hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        lock.confirm("train branch reset").await?;
    }
    push_with_lease_in(
        path,
        url,
        branch,
        from,
        own,
        token,
        reset.as_deref(),
        extra_env,
    )
    .await
    .map_err(|failure| {
        Error::Train(super::ClassifiedError {
            op: "reset",
            pr,
            reason: failure.reason(),
        })
    })
}

/// Reset with an exact remote-head lease. The caller must have proved the train's
/// ownership of the commits and durably recorded its intent first.
#[cfg(test)]
pub(super) async fn push_reset(
    url: &str,
    branch: &str,
    from: &str,
    own: &str,
    merges: &[super::ToolMerge],
    guard: Option<(&hgl_ai_bus::Bus, &crate::lock::LandLock)>,
    token: Option<&str>,
) -> Result<()> {
    hgl_ai_proto::build::check_base(branch)
        .map_err(|_| Error::Invalid("invalid branch name".into()))?;
    hgl_ai_proto::check_head(from).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    hgl_ai_proto::check_head(own).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let Some(dir) = fetch_and_prove_reset(url, own, from, merges, token).await? else {
        return Err(Error::Invalid("train reset provenance not proven".into()));
    };
    push_reset_from_dir(dir.path(), url, branch, from, own, None, guard, token).await
}

/// The `git` command a push and its destination check share. Both inherit the host's
/// Git configuration (global, system and environment, URL rewrites included) alike, so
/// the destination the check resolves is the one the push reaches. `extra_env` is empty
/// in production.
fn publication_command(path: &Path, extra_env: &[(String, String)]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(path)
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
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd
}

/// Where a push of the repository at `path` to remote `remote` would really go: its push
/// URL after every rewrite in the configuration the push itself uses.
pub(crate) async fn push_destination(
    path: &Path,
    remote: &str,
    extra_env: &[(String, String)],
) -> Result<String> {
    let mut cmd = publication_command(path, extra_env);
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        cmd.arg("--git-dir=.")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["remote", "get-url", "--push", remote])
            .output(),
    )
    .await
    .map_err(|_| Error::Invalid("resolving the push destination timed out".into()))?
    .map_err(|_| Error::Invalid("could not run git".into()))?;
    if !out.status.success() {
        return Err(Error::Invalid(
            "could not resolve the push destination".into(),
        ));
    }
    String::from_utf8(out.stdout)
        .map(|url| url.trim().to_owned())
        .map_err(|_| Error::Invalid("could not resolve the push destination".into()))
}

/// Refuse when Git would send a push of the repository at `path` to `url` somewhere else:
/// `url.*.insteadOf` and `pushInsteadOf` rewrites (a fleet host maps GitHub URLs to its
/// forge) change the repository and the principal that receive the write. The repository
/// records `url` as a remote and Git resolves it with the very command setup the push uses
/// ([`push_destination`]), so global, system and environment rewrites apply to both alike.
/// Then the push's [`http_header_reset`], refused before any write if it cannot be expressed.
pub(crate) async fn verified_push_target(
    path: &Path,
    url: &str,
    extra_env: &[(String, String)],
) -> Result<Option<String>> {
    const PROBE: &str = "hgl-ai-push-destination";
    let _ = run(path, &["remote", "remove", PROBE], None).await?;
    let added = run(path, &["remote", "add", PROBE, url], None).await?;
    if !added.status.success() {
        return Err(Error::Invalid(
            "could not record the push destination".into(),
        ));
    }
    let resolved = push_destination(path, PROBE, extra_env).await?;
    let _ = run(path, &["remote", "remove", PROBE], None).await?;
    if resolved != url {
        return Err(Error::Invalid(
            "Git would push to another destination than the one verified; push refused".into(),
        ));
    }
    http_header_reset(url)
}

/// The `-c` setting that clears every `http.extraHeader` the host's Git configuration would
/// add to a push to `url`, or `None` for a destination without HTTP configuration (a local
/// path). Git sends every applicable extra header, from every configuration level, and an
/// empty value clears those read before it. A URL-scoped value outranks a less specific one,
/// so a plain `http.extraHeader=` would leave scoped headers in place; the reset is scoped to
/// `url` itself, which nothing outranks, and `-c` is read after every other source. A header
/// such as `Authorization` would otherwise authenticate the push as whoever it names, not as
/// the writer the caller verified.
pub(crate) fn http_header_reset(url: &str) -> Result<Option<String>> {
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return Ok(None);
    }
    // `-c` splits its argument at the first `=`.
    if url.contains('=') || url.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "the push destination cannot be isolated from configured HTTP headers".into(),
        ));
    }
    Ok(Some(format!("http.{url}.extraHeader=")))
}

/// `header_reset` comes from [`http_header_reset`] for a push bound to a verified writer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn push_with_lease_in(
    path: &Path,
    url: &str,
    branch: &str,
    from: &str,
    to: &str,
    token: Option<&str>,
    header_reset: Option<&str>,
    extra_env: &[(String, String)],
) -> std::result::Result<(), PushFailure> {
    let target = format!("refs/heads/{branch}");
    let lease = format!("--force-with-lease={target}:{from}");
    let refspec = format!("{to}:{target}");
    // Fetch and push use host authentication; errors deliberately omit Git's output and URL.
    let mut cmd = publication_command(path, extra_env);
    configure_git_auth(&mut cmd, Some(url), is_github_https(url), token);
    if let Some(reset) = header_reset {
        cmd.args(["-c", reset]);
    }
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        cmd.arg("--git-dir=.")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["push", "--quiet", &lease, "--", url, &refspec])
            .output(),
    )
    .await
    .map_err(|_| PushFailure::TimedOut)?
    .map_err(|_| PushFailure::SpawnFailed)?;
    if result.status.success() {
        Ok(())
    } else {
        Err(classify_push_stderr(&result.stderr))
    }
}

pub(crate) async fn success(path: &Path, args: &[&str], source: Option<&str>) -> Result<()> {
    if run(path, args, source).await?.status.success() {
        Ok(())
    } else {
        Err(Error::Invalid(format!("git {} failed", args[0])))
    }
}

pub(crate) async fn success_authenticated(
    path: &Path,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<()> {
    if run_authenticated_for(path, None, args, source, token)
        .await?
        .status
        .success()
    {
        Ok(())
    } else {
        Err(Error::Invalid(format!("git {} failed", args[0])))
    }
}

pub(crate) async fn success_authenticated_for(
    path: &Path,
    remote_url: &str,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<()> {
    if run_authenticated_for(path, Some(remote_url), args, source, token)
        .await?
        .status
        .success()
    {
        Ok(())
    } else {
        Err(Error::Invalid(format!("git {} failed", args[0])))
    }
}

pub(crate) async fn run(path: &Path, args: &[&str], source: Option<&str>) -> Result<Output> {
    run_authenticated_for(path, None, args, source, None).await
}

pub(crate) async fn run_authenticated(
    path: &Path,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<Output> {
    run_authenticated_for(path, None, args, source, token).await
}

async fn run_authenticated_for(
    path: &Path,
    remote_url: Option<&str>,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<Output> {
    run_as(path, remote_url, args, source, GitRead::Github(token)).await
}

/// The configuration of a forge Git read (hgl-ai#1220): `Authorization: <header>` for the
/// HTTP remote's origin, as `GIT_CONFIG_*` environment (never in the arguments). Redirects
/// are not followed: Git would send the header on to any redirect target.
fn header_config(remote_url: Option<&str>, header: &str) -> Result<[(&'static str, String); 5]> {
    let origin = remote_url
        .and_then(crate::exec::origin_of)
        .ok_or_else(|| Error::Invalid("a forge Git read needs an HTTP remote".into()))?;
    Ok([
        ("GIT_CONFIG_COUNT", "2".into()),
        ("GIT_CONFIG_KEY_0", format!("http.{origin}/.extraHeader")),
        ("GIT_CONFIG_VALUE_0", format!("Authorization: {header}")),
        ("GIT_CONFIG_KEY_1", "http.followRedirects".into()),
        ("GIT_CONFIG_VALUE_1", "false".into()),
    ])
}

/// [`header_config`], with no credential helper asked and no GitHub token in reach.
fn configure_header_auth(
    cmd: &mut tokio::process::Command,
    remote_url: Option<&str>,
    header: &str,
) -> Result<()> {
    let config = header_config(remote_url, header)?;
    cmd.env_remove("GH_TOKEN")
        .env_remove("GH_ENTERPRISE_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ENTERPRISE_TOKEN")
        .args(["-c", "credential.helper="])
        .envs(config);
    Ok(())
}

async fn run_as(
    path: &Path,
    remote_url: Option<&str>,
    args: &[&str],
    source: Option<&str>,
    auth: GitRead<'_>,
) -> Result<Output> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(path)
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
    let inferred_url = remote_url.or_else(|| {
        args.iter()
            .copied()
            .find(|arg| arg.starts_with("https://") || arg.starts_with("http://"))
    });
    let github_remote = matches!(args.first().copied(), Some("fetch" | "ls-remote"))
        && args.iter().any(|arg| is_github_https(arg));
    match auth {
        GitRead::Github(token) => configure_git_auth(&mut cmd, inferred_url, github_remote, token),
        GitRead::Header(header) => configure_header_auth(&mut cmd, inferred_url, header)?,
    }
    if args[0] != "fetch" && args[0] != "ls-remote" {
        cmd.args(["-c", "core.attributesFile=/dev/null"])
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_ATTR_SOURCE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", path.join("unused-global-config"))
            .env("GIT_ATTR_NOSYSTEM", "1");
    }
    if let Some(source) = source {
        cmd.arg(format!("--attr-source={source}"));
    }
    if args[0] == "commit-tree" {
        cmd.env("GIT_AUTHOR_NAME", "hgl-ai")
            .env("GIT_AUTHOR_EMAIL", "train@example.invalid")
            .env("GIT_COMMITTER_NAME", "hgl-ai")
            .env("GIT_COMMITTER_EMAIL", "train@example.invalid")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z");
    }
    tokio::time::timeout(Duration::from_secs(60), cmd.args(args).output())
        .await
        .map_err(|_| Error::Invalid(format!("git {} timed out", args[0])))?
        .map_err(|_| Error::Invalid(format!("could not run git {}", args[0])))
}

/// Test probes shared by the batch and train push tests: a host Git configuration, and the
/// requests a scripted HTTP remote receives.
#[cfg(test)]
pub(crate) mod push_probe {
    /// Global Git configuration with `lines`, as a push's environment would carry it.
    pub(crate) fn global(dir: &std::path::Path, name: &str, lines: &str) -> Vec<(String, String)> {
        let file = dir.join(format!("{name}.gitconfig"));
        std::fs::write(&file, lines).unwrap();
        vec![
            ("GIT_CONFIG_GLOBAL".into(), file.display().to_string()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ]
    }

    /// Every request the scripted HTTP remote on `listener` receives while `push` runs: it
    /// records the request head and answers 404, which ends the push.
    pub(crate) async fn requests_during<F: std::future::Future>(
        listener: std::sync::Arc<tokio::net::TcpListener>,
        push: F,
    ) -> Vec<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        let remote = tokio::spawn(async move {
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).to_ascii_lowercase());
                let _ = conn
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        push.await;
        remote.abort();
        let seen = seen.lock().unwrap().clone();
        assert!(!seen.is_empty(), "the push reached the remote");
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::process::Command;

    #[test]
    fn a_forge_git_read_carries_its_header_in_the_environment_and_follows_no_redirect() {
        let url = "http://127.0.0.1:3000/acme/alpha.git";
        let config = header_config(Some(url), "Basic forge-secret").unwrap();
        assert_eq!(
            config.map(|(k, v)| format!("{k}={v}")),
            [
                "GIT_CONFIG_COUNT=2",
                "GIT_CONFIG_KEY_0=http.http://127.0.0.1:3000/.extraHeader",
                "GIT_CONFIG_VALUE_0=Authorization: Basic forge-secret",
                "GIT_CONFIG_KEY_1=http.followRedirects",
                "GIT_CONFIG_VALUE_1=false",
            ]
        );
        assert!(header_config(Some("git@forge:acme/alpha.git"), "x").is_err());
        assert!(header_config(None, "x").is_err());
    }

    struct Repo(tempfile::TempDir);
    impl Repo {
        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .current_dir(self.0.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", self.0.path().join("no-config"))
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().into()
        }
        fn commit(&self, file: &str, text: &str) -> String {
            std::fs::write(self.0.path().join(file), text).unwrap();
            self.git(&["add", file]);
            self.git(&["commit", "-qm", "test"]);
            self.git(&["rev-parse", "HEAD"])
        }
    }

    #[tokio::test]
    async fn authenticated_git_reads_configure_credential_helper() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "--bare", "-q"]);
        let output = run_authenticated(
            repo.0.path(),
            &["config", "--get", "credential.helper"],
            None,
            Some("not-a-real-token"),
        )
        .await
        .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "!gh auth git-credential"
        );
    }

    #[tokio::test]
    async fn predicts_contained_clean_and_conflict() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        let base = repo.commit("shared", "base\n");
        repo.git(&["switch", "-qc", "car"]);
        let car = repo.commit("shared", "car\n");
        repo.git(&["switch", "-q", "main"]);
        let clean = repo.commit("other", "other\n");
        let url = repo.0.path().to_str().unwrap();
        assert_eq!(
            predict(url, &car, &base).await.unwrap(),
            Prediction::Contained
        );
        assert!(matches!(
            predict(url, &car, &clean).await.unwrap(),
            Prediction::Clean(_)
        ));
        let conflict = repo.commit("shared", "main\n");
        assert_eq!(
            predict(url, &car, &conflict).await.unwrap(),
            Prediction::Conflict(vec!["\"shared\"".into()])
        );
        assert_eq!(
            conflicting_heads(
                url,
                &conflict,
                &[&base, &car, &clean, &conflict],
                GitRead::Github(None),
            )
            .await
            .unwrap(),
            [car].into()
        );
    }

    /// hgl-ai#600: a car built on the car ahead lands the same tree once that car lands
    /// with a merge commit; an unrelated landing changes it; a conflict has none.
    #[tokio::test]
    async fn merged_tree_survives_a_landing_ahead_and_changes_with_main() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        let m1 = repo.commit("shared", "base\n");
        repo.git(&["switch", "-qc", "ahead"]);
        let ahead = repo.commit("a", "a\n");
        let car = repo.commit("b", "b\n");
        repo.git(&["switch", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land ahead", &ahead]);
        let m2 = repo.git(&["rev-parse", "HEAD"]);
        let url = repo.0.path().to_str().unwrap();
        let built = merged_tree(url, &car, &ahead, None).await.unwrap();
        assert_eq!(
            built,
            Some(repo.git(&["rev-parse", &format!("{car}^{{tree}}")]))
        );
        assert_eq!(merged_tree(url, &car, &m2, None).await.unwrap(), built);
        assert_eq!(merged_tree(url, &car, &m1, None).await.unwrap(), built);
        let m3 = repo.commit("unrelated", "u\n");
        let moved = merged_tree(url, &car, &m3, None).await.unwrap();
        assert!(moved.is_some() && moved != built);
        let conflict = repo.commit("b", "main\n");
        assert_eq!(merged_tree(url, &car, &conflict, None).await.unwrap(), None);
    }

    /// Codex on #632: with `merge=union` the merge order shows in the tree. The landing
    /// tree is the builder's: the base checked out and the head merged into it.
    #[tokio::test]
    async fn merged_tree_merges_in_the_builders_direction() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        repo.commit(".gitattributes", "u merge=union\n");
        repo.commit("u", "x\n");
        repo.git(&["switch", "-qc", "car"]);
        let car = repo.commit("u", "x\nhead\n");
        repo.git(&["switch", "-q", "main"]);
        let base = repo.commit("u", "x\nbase\n");
        let url = repo.0.path().to_str().unwrap();
        let tree = merged_tree(url, &car, &base, None).await.unwrap();
        repo.git(&["merge", "-q", "--no-edit", &car]);
        assert_eq!(
            std::fs::read_to_string(repo.0.path().join("u")).unwrap(),
            "x\nbase\nhead\n"
        );
        assert_eq!(tree, Some(repo.git(&["rev-parse", "HEAD^{tree}"])));
    }

    #[test]
    fn conflict_paths_escape_control_characters_and_redact_secrets() {
        assert_eq!(display_conflict_path(b"path\n\tname"), "\"path\\n\\tname\"");
        assert_eq!(
            display_conflict_path(format!("ghp_{}", "a".repeat(36)).as_bytes()),
            "[redacted path]"
        );
        assert_eq!(display_conflict_path(&[b'a'; 161]), "[redacted path]");
        assert_eq!(display_conflict_path(&[0xff]), "[non-UTF-8 path]");
    }
    #[tokio::test]
    async fn reset_requires_every_first_parent_merge_to_be_recorded() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        repo.commit("base", "base");
        repo.git(&["switch", "-qc", "car"]);
        let own = repo.commit("own", "own");
        repo.git(&["switch", "-q", "main"]);
        let ahead = repo.commit("ahead", "ahead");
        repo.git(&["switch", "-q", "car"]);
        repo.git(&["merge", "--no-ff", "-qm", "train", &ahead]);
        let merged = repo.git(&["rev-parse", "HEAD"]);
        let recorded = super::super::ToolMerge {
            from: own.clone(),
            ahead: ahead.clone(),
            head: merged.clone(),
        };
        let url = repo.0.path().to_str().unwrap();
        assert!(
            reset_proven(url, &own, &merged, std::slice::from_ref(&recorded))
                .await
                .unwrap()
        );
        assert!(!reset_proven(url, &own, &merged, &[]).await.unwrap());
        let foreign = repo.commit("foreign", "foreign");
        assert!(
            !reset_proven(url, &own, &foreign, std::slice::from_ref(&recorded))
                .await
                .unwrap()
        );
        let mut wrong = recorded;
        wrong.ahead = own.clone();
        assert!(!reset_proven(url, &own, &merged, &[wrong]).await.unwrap());
    }
    #[tokio::test]
    async fn reset_lease_rejects_intervening_push() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        repo.commit("base", "base");
        repo.git(&["switch", "-qc", "car"]);
        let own = repo.commit("own", "own");
        repo.git(&["switch", "-q", "main"]);
        let ahead = repo.commit("ahead", "ahead");
        repo.git(&["switch", "-q", "car"]);
        repo.git(&["merge", "--no-ff", "-qm", "train", &ahead]);
        let merged = repo.git(&["rev-parse", "HEAD"]);
        let ledger = [super::super::ToolMerge {
            from: own.clone(),
            ahead,
            head: merged.clone(),
        }];
        let remote = tempfile::tempdir().unwrap();
        let remote_url = remote.path().to_str().unwrap();
        repo.git(&["clone", "-q", "--bare", ".", remote_url]);
        let foreign = repo.commit("foreign", "foreign");
        repo.git(&["push", "-q", remote_url, "car"]);
        assert!(
            push_reset(remote_url, "car", &merged, &own, &ledger, None, None)
                .await
                .is_err()
        );
        let current = Command::new("git")
            .args(["--git-dir", remote_url, "rev-parse", "refs/heads/car"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(current.stdout).unwrap().trim(), foreign);
    }
    #[tokio::test]
    async fn author_merge_requires_both_ancestors_and_no_new_nonmerge_commits() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        repo.commit("base", "base");
        repo.git(&["switch", "-qc", "car"]);
        let own = repo.commit("own", "own");
        repo.git(&["switch", "-q", "main"]);
        let ahead = repo.commit("ahead", "ahead");
        repo.git(&["switch", "-q", "car"]);
        repo.git(&["merge", "--no-ff", "-qm", "resolve", &ahead]);
        let merged = repo.git(&["rev-parse", "HEAD"]);
        let url = repo.0.path().to_str().unwrap();
        assert!(
            author_merge_valid(url, &own, &own, &merged, &ahead)
                .await
                .unwrap()
        );
        assert!(
            !author_merge_valid(url, &own, &own, &own, &ahead)
                .await
                .unwrap()
        );
        // A foxtrot has both commits as ancestors but reverses the branch lineage.
        repo.git(&["switch", "-qc", "foxtrot", &ahead]);
        repo.git(&["merge", "--no-ff", "-qm", "foxtrot", &own]);
        let foxtrot = repo.git(&["rev-parse", "HEAD"]);
        assert!(
            !author_merge_valid(url, &own, &own, &foxtrot, &ahead)
                .await
                .unwrap()
        );
        repo.git(&["switch", "-q", "car"]);
        let extra = repo.commit("extra", "extra");
        assert!(
            !author_merge_valid(url, &own, &own, &extra, &ahead)
                .await
                .unwrap()
        );
        // Both own and ahead are ancestors of merged, but it has discarded the
        // expected previous head: an unauthorized force-push must not be adopted.
        assert!(
            !author_merge_valid(url, &own, &extra, &merged, &ahead)
                .await
                .unwrap()
        );
    }
    #[tokio::test]
    async fn dry_run_predicts_conflict_against_synthetic_car_ahead() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        let base = repo.commit("shared", "base\n");
        repo.git(&["switch", "-qc", "one"]);
        let one = repo.commit("shared", "one\n");
        repo.git(&["switch", "-q", "main"]);
        repo.git(&["switch", "-qc", "two", &base]);
        let two = repo.commit("shared", "two\n");
        repo.git(&["switch", "-q", "main"]);
        let main = repo.commit("main", "main\n");
        let planned = predict_chain(
            repo.0.path().to_str().unwrap(),
            &main,
            &[(1, one), (2, two)],
        )
        .await
        .unwrap();
        assert!(matches!(&planned[0], (1, Prediction::Clean(_))));
        assert_eq!(
            planned[1],
            (2, Prediction::Conflict(vec!["\"shared\"".into()]))
        );
    }
    #[tokio::test]
    async fn untrusted_branch_and_remote_errors_are_not_echoed() {
        let sha = "a".repeat(40);
        let error = push_reset(
            "unused",
            "branch\nprivate-value",
            &sha,
            &sha,
            &[],
            None,
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!error.contains("private-value"));
        let missing = tempfile::tempdir().unwrap().path().join("private-value");
        let error = predict(missing.to_str().unwrap(), &sha, &sha)
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("private-value"));
        assert!(error.len() < 200);
    }

    #[test]
    fn classifies_push_failures_without_echoing_untrusted_stderr() {
        let cases: &[(&str, PushFailure)] = &[
            (
                "To https://github.com/o/r.git\n ! [rejected] deadbeef -> secret-branch (stale info)\n",
                PushFailure::LeaseMismatch,
            ),
            (
                "remote: refusing to allow a Personal Access Token to create or update workflow `.github/workflows/secret.yml` without `workflow` scope\n ! [remote rejected] deadbeef -> car (pre-receive hook declined)\n",
                PushFailure::WorkflowScope,
            ),
            (
                "remote: Permission to o/r.git denied to secret-bot.\nfatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 403\n",
                PushFailure::NoPushAccess,
            ),
            (
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled\n",
                PushFailure::AuthFailed,
            ),
            (
                "remote: error: GH006: Protected branch update failed for refs/heads/secret.\n",
                PushFailure::ProtectedBranch,
            ),
            (
                "remote: Repository not found.\nfatal: repository 'https://github.com/o/secret.git/' not found\n",
                PushFailure::RepoNotFound,
            ),
            (
                "fatal: unable to access 'https://github.com/o/secret.git/': The requested URL returned error: 429\n",
                PushFailure::RateLimited,
            ),
            (
                "fatal: unable to access 'https://github.com/o/secret.git/': The requested URL returned error: 502\n",
                PushFailure::RemoteUnavailable,
            ),
            (
                " ! [remote rejected] deadbeef -> secret (pre-receive hook declined)\n",
                PushFailure::ProtectedBranch,
            ),
            (
                " ! [remote rejected] deadbeef -> secret (custom hook message)\n",
                PushFailure::RemoteRejected,
            ),
            (
                "fatal: unexpected secret failure\n",
                PushFailure::PushFailed,
            ),
        ];
        for (stderr, expected) in cases {
            let classified = classify_push_stderr(stderr.as_bytes());
            assert_eq!(classified, *expected, "stderr: {stderr}");
            assert!(!classified.reason().contains("secret"));
        }
    }

    #[tokio::test]
    async fn github_https_configures_gh_credential_helper_without_explicit_token() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "--bare", "-q"]);
        let mut cmd = tokio::process::Command::new("git");
        configure_git_auth(
            &mut cmd,
            Some("https://github.com/o/r.git"),
            is_github_https("https://github.com/o/r.git"),
            None,
        );
        let output = cmd
            .current_dir(repo.0.path())
            .args(["config", "--get", "credential.helper"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", repo.0.path().join("none"))
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "!gh auth git-credential"
        );
        assert!(!is_github_https("/srv/git/r.git"));
        assert!(!is_github_https("git@github.com:o/r.git"));
    }

    #[tokio::test]
    async fn configure_git_auth_selects_host_slot_and_clears_alternatives() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("probe.draft");
        let probe = dir.path().join("probe");
        std::fs::write(
            &draft,
            r#"#!/bin/sh
set -eu
classify() {
  case "${1:-}" in
    "") printf 'empty' ;;
    "ent-git-secret") printf 'ent-git' ;;
    "pub-git-secret") printf 'pub-git' ;;
    *) printf 'other' ;;
  esac
}
printf 'GH_TOKEN=%s|GH_ENTERPRISE_TOKEN=%s|GITHUB_TOKEN=%s|GITHUB_ENTERPRISE_TOKEN=%s\n' \
  "$(classify "${GH_TOKEN:-}")" \
  "$(classify "${GH_ENTERPRISE_TOKEN:-}")" \
  "$(classify "${GITHUB_TOKEN:-}")" \
  "$(classify "${GITHUB_ENTERPRISE_TOKEN:-}")"
"#,
        )
        .unwrap();
        assert!(
            std::process::Command::new("cp")
                .args([&draft, &probe])
                .status()
                .unwrap()
                .success()
        );
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700)).unwrap();

        let run_probe = async |url: &str, token: &str| {
            let mut cmd = tokio::process::Command::new(&probe);
            // Seed all four slots with synthetic ambient values to prove configure_git_auth clears alternatives.
            cmd.env("GH_TOKEN", "ambient-1")
                .env("GH_ENTERPRISE_TOKEN", "ambient-2")
                .env("GITHUB_TOKEN", "ambient-3")
                .env("GITHUB_ENTERPRISE_TOKEN", "ambient-4");
            configure_git_auth(&mut cmd, Some(url), false, Some(token));
            let out = cmd.output().await.unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };

        assert_eq!(
            run_probe(
                "https://forge-ent.example.test/service/ent-owner/beta.git",
                "ent-git-secret"
            )
            .await,
            "GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=ent-git|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty"
        );
        assert_eq!(
            run_probe("https://github.com/pub-owner/alpha.git", "pub-git-secret").await,
            "GH_TOKEN=pub-git|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty"
        );
    }

    /// A car branch `car` the train merged `ahead` into (`merged`), its own head (`own`),
    /// and a bare copy holding both, as a reset push's scratch repository.
    fn reset_fixture() -> (Repo, String, String, tempfile::TempDir) {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        repo.commit("base", "base");
        repo.git(&["switch", "-qc", "car"]);
        let own = repo.commit("own", "own");
        repo.git(&["switch", "-q", "main"]);
        let ahead = repo.commit("ahead", "ahead");
        repo.git(&["switch", "-q", "car"]);
        repo.git(&["merge", "--no-ff", "-qm", "train", &ahead]);
        let merged = repo.git(&["rev-parse", "HEAD"]);
        let scratch = tempfile::tempdir().unwrap();
        repo.git(&[
            "clone",
            "-q",
            "--bare",
            ".",
            scratch.path().join("r").to_str().unwrap(),
        ]);
        (repo, merged, own, scratch)
    }

    fn head_of(remote: &str, branch: &str) -> String {
        let out = Command::new("git")
            .args([
                "--git-dir",
                remote,
                "rev-parse",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// R16 P2 on #983: the train reset push, like the batch's, goes only where Git really
    /// sends it. A host rewrite (`pushInsteadOf` or `insteadOf`, as a fleet host maps GitHub
    /// URLs to its forge) would push as another principal to another repository: refused
    /// before any write, neither repository changed. Without one, the reset lands.
    #[tokio::test]
    async fn a_reset_push_goes_only_to_the_verified_destination() {
        use super::push_probe::global;
        let (repo, merged, own, scratch) = reset_fixture();
        let dir = scratch.path().join("r");
        let remote = tempfile::tempdir().unwrap();
        let remote_url = remote.path().to_str().unwrap();
        repo.git(&["clone", "-q", "--bare", ".", remote_url]);
        let elsewhere = tempfile::tempdir().unwrap();
        let elsewhere_url = elsewhere.path().to_str().unwrap();
        repo.git(&["clone", "-q", "--bare", ".", elsewhere_url]);
        let config = tempfile::tempdir().unwrap();
        let rewrite = format!("[url \"{elsewhere_url}\"]\n\tpushInsteadOf = {remote_url}\n");
        for (key, lines) in [
            ("pushInsteadOf", rewrite.clone()),
            ("insteadOf", rewrite.replace("pushInsteadOf", "insteadOf")),
        ] {
            let env = global(config.path(), key, &lines);
            let err = push_reset_from_dir_in(
                &dir,
                remote_url,
                "car",
                &merged,
                &own,
                Some(7),
                None,
                None,
                &env,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(&err, Error::Train(c) if c.reason == "push destination not verified"),
                "{key}: {err}"
            );
            assert_eq!(head_of(remote_url, "car"), merged, "{key}");
            assert_eq!(head_of(elsewhere_url, "car"), merged, "{key}");
        }
        let plain = global(config.path(), "plain", "");
        push_reset_from_dir_in(
            &dir,
            remote_url,
            "car",
            &merged,
            &own,
            Some(7),
            None,
            None,
            &plain,
        )
        .await
        .unwrap();
        assert_eq!(head_of(remote_url, "car"), own);
        assert_eq!(head_of(elsewhere_url, "car"), merged);
    }

    /// R16 P2 on #983: the train reset push sends no HTTP header the host's Git
    /// configuration would add (an `Authorization` header would authenticate it as whoever
    /// it names, not as the provider's writer chosen for it): neither a plain, a URL-scoped,
    /// a prefix-scoped nor an environment one.
    #[tokio::test]
    async fn the_reset_push_sends_no_configured_http_header() {
        use super::push_probe::{global, requests_during};
        let (_repo, merged, own, scratch) = reset_fixture();
        let dir = scratch.path().join("r");
        let config = tempfile::tempdir().unwrap();
        let listener =
            std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{base}/owner/demo.git");
        let mut env = global(
            config.path(),
            "headers",
            &format!(
                "[http]\n\textraHeader = Authorization: Basic plain\n\textraHeader = X-Trace: 1\n\
                 [http \"{base}/owner\"]\n\textraHeader = Authorization: Basic prefix\n\
                 [http \"{url}\"]\n\textraHeader = Authorization: Basic scoped\n"
            ),
        );
        env.extend([
            ("NO_PROXY".into(), "*".into()),
            ("no_proxy".into(), "*".into()),
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), format!("http.{url}.extraHeader")),
            (
                "GIT_CONFIG_VALUE_0".into(),
                "Authorization: Basic env".into(),
            ),
        ]);
        let requests = requests_during(listener, async {
            let err =
                push_reset_from_dir_in(&dir, &url, "car", &merged, &own, Some(7), None, None, &env)
                    .await
                    .unwrap_err();
            assert!(matches!(err, Error::Train(_)), "{err}");
        })
        .await;
        for request in requests {
            for header in ["authorization", "x-trace"] {
                assert!(!request.contains(header), "{request}");
            }
        }
    }

    #[tokio::test]
    async fn push_reset_classifies_lease_mismatch_and_remote_refusals() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        repo.commit("base", "base");
        repo.git(&["switch", "-qc", "car"]);
        let own = repo.commit("own", "own");
        repo.git(&["switch", "-q", "main"]);
        let ahead = repo.commit("ahead", "ahead");
        repo.git(&["switch", "-q", "car"]);
        repo.git(&["merge", "--no-ff", "-qm", "train", &ahead]);
        let merged = repo.git(&["rev-parse", "HEAD"]);
        let ledger = [super::super::ToolMerge {
            from: own.clone(),
            ahead,
            head: merged.clone(),
        }];
        let remote = tempfile::tempdir().unwrap();
        let remote_url = remote.path().to_str().unwrap();
        repo.git(&["clone", "-q", "--bare", ".", remote_url]);

        // Pre-receive hook simulating GitHub's workflow-scope refusal.
        let hook = remote.path().join("hooks/pre-receive");
        std::fs::write(
            &hook,
            "#!/bin/sh\necho 'refusing to allow a Personal Access Token to create or update workflow `.github/workflows/secret.yml` without `workflow` scope' >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let err = push_reset(remote_url, "car", &merged, &own, &ledger, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "reset refused: workflow scope required");
        assert!(!err.to_string().contains("secret"));

        // Pre-receive hook simulating HTTP 403 / no push access.
        std::fs::write(
            &hook,
            "#!/bin/sh\necho 'Permission to o/r.git denied to secret-user.' >&2\nexit 1\n",
        )
        .unwrap();
        let err = push_reset(remote_url, "car", &merged, &own, &ledger, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "reset refused: no push access");
        assert!(!err.to_string().contains("secret"));

        // Remove hook and advance remote branch so --force-with-lease fails with lease mismatch.
        std::fs::remove_file(&hook).unwrap();
        let _foreign = repo.commit("foreign", "foreign");
        repo.git(&["push", "-q", remote_url, "car"]);
        let err = push_reset(remote_url, "car", &merged, &own, &ledger, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "reset refused: lease mismatch");
    }
}
