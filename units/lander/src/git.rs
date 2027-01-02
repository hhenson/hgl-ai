//! Isolated bare Git workspace copied from the forge for the lander.
//!
//! Every operation runs with ambient Git config and hooks disabled so host-level URL
//! rewrites or user credentials never leak between remotes.

mod memo;
pub(crate) use memo::preview;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::standing::fails;
use anyhow::Result;

/// The all-zero ref sentinel never names an object, even at full width.
pub(crate) fn full_head(s: &str) -> bool {
    hgl_ai_kit::hub::is_head(s) && s.bytes().any(|b| b != b'0')
}

fn invalid(why: impl Into<String>) -> anyhow::Error {
    anyhow::Error::msg(why.into())
}
fn check_head(s: &str) -> Result<()> {
    anyhow::ensure!(full_head(s), "invalid Git object id");
    Ok(())
}
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// The largest file of a commit that is read whole. A change can hold one of any size.
const MOST_BYTES: u64 = 1 << 20;

/// Largest diff text of a change that the lander reads.
pub(crate) const MOST_DIFF: usize = 4 << 20;

/// Largest commit log, path list or commit list of a change that the lander reads.
pub(crate) const MOST_LIST: usize = MOST_BYTES as usize;

/// Largest `units/` tree inventory that the lander reads.
pub(crate) const MOST_TREE: usize = 4 << 20;

/// Largest combined batch of files read together in [GitWorkspace::texts].
const MOST_BATCH: usize = 8 << 20;

/// As many files as [GitWorkspace::texts] always reads together, whatever their sizes.
/// What is left of [MOST_BATCH] is for the headers.
pub(crate) const SURE_BATCH: usize = MOST_BATCH / MOST_BYTES as usize - 1;

/// Safety limit on stdout of any other Git command.
const MOST_STDOUT: usize = 64 << 20;

/// Most bytes kept from a Git command's stderr; the rest is drained.
const MOST_STDERR: u64 = MOST_BYTES;

/// Most bytes kept from `git merge-tree` stdout; exit 0 writes one tree id.
const MERGE_TREE_STDOUT: u64 = 4096;

/// A larger file is not read. The fault is the commit's, so the error is an
/// [Unmet](crate::standing::Unmet), which no fault of git is.
pub(crate) fn small_enough(path: &str, size: u64) -> Result<()> {
    if size <= MOST_BYTES {
        return Ok(());
    }
    let why = format!("{path} has {size} bytes, and the lander reads {MOST_BYTES} at most");
    Err(fails(1, why))
}

fn too_large(what: &str, limit: usize) -> anyhow::Error {
    fails(
        1,
        format!("{what} exceeds {limit} bytes, and the lander reads {limit} at most"),
    )
}

#[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
enum StdoutLimit {
    /// Fail with [TooLarge] once stdout passes this many bytes.
    Exact(usize),
    /// Keep at most this many bytes and drain the rest.
    Cap(u64),
}

#[derive(Debug)]
struct TooLarge(usize);

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "git output exceeds {} bytes, and the lander reads {} at most",
            self.0, self.0
        )
    }
}

impl std::error::Error for TooLarge {}

/// What a push of refs that move together came to. A push that was not taken
/// can still have moved them: only the remote's refs say.
pub struct Pushed {
    pub taken: bool,
    /// Git saw another old value and sent nothing.
    pub stale: bool,
    /// Only a safe diagnostic may be displayed.
    pub output: String,
    /// Untrusted stderr, for receiver protocol parsing only.
    pub(crate) receiver: String,
}

#[cfg(feature = "integration")]
impl Pushed {
    /// The structured refusal for this attempt, if the receiver sent one.
    pub fn refusal(&self, nonce: &str) -> Option<crate::attempt::Refusal> {
        crate::attempt::Refusal::read(&self.receiver, nonce)
    }
}

pub(super) enum PushStatus {
    Pushed,
    Rejected,
}

// Require Git's complete, single-ref porcelain report for this exact update.
// In particular a remote failure (no status received) is ambiguous.
fn rejected(stdout: &[u8], refspec: &str) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    let mut lines = text.lines();
    let (Some(to), Some(status), Some("Done"), None) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return false;
    };
    to.starts_with("To ")
        && status
            .strip_prefix(&format!("!\t{refspec}\t"))
            .is_some_and(|s| s.starts_with("[remote rejected] (") || s.starts_with("[rejected] ("))
}

#[cfg(test)]
#[test]
fn only_an_explicit_rejection_for_the_requested_ref_excludes_a_push() {
    let spec = "abc:refs/heads/main";
    let report = |status: &str| format!("To origin\n!\t{spec}\t{status} (reason)\nDone\n");
    for status in ["[rejected]", "[remote rejected]"] {
        let text = report(status);
        assert!(rejected(text.as_bytes(), spec));
        assert!(!rejected(text.as_bytes(), "def:refs/heads/main"));
        assert!(!rejected(text.trim_end_matches("Done\n").as_bytes(), spec));
    }
    assert!(!rejected(report("[remote failure]").as_bytes(), spec));
    assert!(!rejected(b"", spec));
}

/// Provider-owned Git HTTP authentication. Credentials are passed only via scoped
/// `GIT_CONFIG_*` environment variables, never in command arguments or error text.
#[derive(Clone, PartialEq, Eq)]
pub enum GitAuth {
    None,
    /// Value for the HTTP `Authorization` header (for example `Basic ...` or `token ...`).
    HttpAuthHeader(String),
}

/// Configured Git remote endpoint returned by a forge provider.
#[derive(Clone, PartialEq, Eq)]
pub struct GitEndpoint {
    pub url: String,
    pub auth: GitAuth,
}

fn remote_cause(stderr: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    for (cause, patterns) in [
        (
            "name resolution failed",
            &[
                "could not resolve host",
                "could not resolve hostname",
                "name or service not known",
            ][..],
        ),
        (
            "authentication failed",
            &[
                "authentication failed",
                "could not read username",
                "returned error: 401",
                "permission denied (publickey)",
            ],
        ),
        (
            "access denied",
            &["returned error: 403", "permission denied"],
        ),
        (
            "certificate check failed",
            &["certificate verify failed", "ssl certificate problem"],
        ),
        (
            "connection failed",
            &[
                "connection refused",
                "failed to connect",
                "connection timed out",
            ],
        ),
        (
            "repository unavailable",
            &[
                "repository not found",
                "does not appear to be a git repository",
            ],
        ),
    ] {
        if patterns.iter().any(|&pattern| text.contains(pattern)) {
            return cause;
        }
    }
    "unknown remote failure"
}

#[cfg(test)]
#[test]
fn only_known_git_causes_leave_the_process() {
    for (stderr, cause) in [
        (
            "fatal: Authentication failed for 'private'",
            "authentication failed",
        ),
        (
            "fatal: Could not resolve host: private",
            "name resolution failed",
        ),
        ("remote: private", "unknown remote failure"),
    ] {
        assert_eq!(remote_cause(stderr.as_bytes()), cause);
    }
}

impl GitEndpoint {
    pub fn unauthenticated(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth: GitAuth::None,
        }
    }
}

/// Isolated bare Git workspace used for forge landings and release-back Git operations.
pub struct GitWorkspace {
    memo: memo::Memo,
    dir: tempfile::TempDir,
    landing_urls: Option<(String, String)>,
    timeout: Duration,
    /// See [Self::was_cut].
    cut: AtomicBool,
}

impl GitWorkspace {
    /// Create and initialize a fresh bare repository inside `$TMPDIR`.
    pub async fn new() -> Result<Self> {
        let dir =
            tempfile::tempdir().map_err(|_| invalid("cannot create temporary Git workspace"))?;
        let ws = Self {
            memo: Default::default(),
            dir,
            landing_urls: None,
            timeout: GIT_TIMEOUT,
            cut: AtomicBool::new(false),
        };
        ws.run_checked(&["init", "--bare", "--quiet", "--template="], None, None)
            .await?;
        Ok(ws)
    }

    /// The primary must stay at the checked repository, even on the same origin.
    /// The unauthenticated staging mirror retains normal Git transport behavior.
    pub(super) async fn for_landing(forge: &GitEndpoint, mirror: &GitEndpoint) -> Result<Self> {
        let mut ws = Self::new().await?;
        ws.landing_urls = Some((forge.url.clone(), mirror.url.clone()));
        Ok(ws)
    }

    fn failure(&self, endpoint: &GitEndpoint, command: &str, out: &Output) -> anyhow::Error {
        let role = match &self.landing_urls {
            Some((forge, _)) if *forge == endpoint.url => "forge",
            Some((_, mirror)) if *mirror == endpoint.url => "mirror",
            _ => "remote",
        };
        let verb = match command {
            "ls-remote" | "push" | "fetch" => command,
            _ => "command",
        };
        invalid(format!(
            "git {verb} failed on {} ({}, {})",
            role,
            out.status,
            remote_cause(&out.stderr)
        ))
    }

    /// How long each command has from now on.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Whether a command was killed, by its time limit or a signal. It can have left a
    /// lock, which fails each later command that needs it.
    pub fn was_cut(&self) -> bool {
        self.cut.load(Ordering::Relaxed)
    }

    async fn exec(
        &self,
        cmd: tokio::process::Command,
        stdin: Option<&[u8]>,
        name: &str,
    ) -> Result<Output> {
        self.exec_limited(cmd, stdin, name, StdoutLimit::Exact(MOST_STDOUT))
            .await
    }

    async fn execute(
        &self,
        cmd: tokio::process::Command,
        stdin: Option<&[u8]>,
        name: &str,
        limit: StdoutLimit,
    ) -> Result<Output> {
        #[cfg(all(test, unix))]
        if let Ok(result) = COUNTING.try_with(|run| run(&cmd, stdin, name)) {
            return result;
        }
        let done = exec_with_timeout(cmd, stdin, name, self.timeout, limit).await;
        if !done.as_ref().is_ok_and(|out| out.status.code().is_some()) {
            self.cut.store(true, Ordering::Relaxed);
        }
        done
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Resolve a rev to a 40-character lowercase commit SHA.
    pub async fn resolve_commit(&self, rev: &str) -> Result<String> {
        let out = self
            .run_checked(
                &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
                None,
                None,
            )
            .await?;
        let sha = out.trim().to_string();
        check_head(&sha)?;
        Ok(sha)
    }

    /// An unreadable object store is not proof a dispatched merge missed.
    pub async fn commit_exists(&self, rev: &str) -> Result<bool> {
        check_head(rev)?;
        let result = self
            .run_checked(
                &["cat-file", "--batch-check=%(objecttype)"],
                None,
                Some(format!("{rev}\n").as_bytes()),
            )
            .await?;
        match result.trim() {
            "commit" => Ok(true),
            missing if missing == format!("{rev} missing") => Ok(false),
            _ => Err(invalid("could not verify Git commit")),
        }
    }

    /// Return the tree SHA of `commit`.
    pub async fn tree_of(&self, commit: &str) -> Result<String> {
        let out = self
            .run_checked(
                &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
                None,
                None,
            )
            .await?;
        let sha = out.trim().to_string();
        check_head(&sha)?;
        Ok(sha)
    }

    /// Return the ordered parent commit SHAs of `commit`.
    pub async fn parents_of(&self, commit: &str) -> Result<Vec<String>> {
        let out = self
            .run_checked(&["rev-list", "--parents", "-n", "1", commit], None, None)
            .await?;
        let mut parts = out.split_whitespace();
        let Some(self_sha) = parts.next() else {
            return Err(invalid("git rev-list returned empty parent list"));
        };
        check_head(self_sha)?;
        let mut parents = Vec::new();
        for p in parts {
            check_head(p)?;
            parents.push(p.to_string());
        }
        Ok(parents)
    }

    /// Return true iff `ancestor` exists in the workspace and is an ancestor of `descendant`.
    pub async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        if !self.commit_exists(ancestor).await? || !self.commit_exists(descendant).await? {
            return Ok(false);
        }
        self.known_ancestor(ancestor, descendant).await
    }

    /// For verified commits, missing objects are errors, never cacheable negatives.
    pub(crate) async fn known_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let out = self
            .run_raw(
                &["merge-base", "--is-ancestor", ancestor, descendant],
                None,
                None,
            )
            .await?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(invalid("git merge-base --is-ancestor failed")),
        }
    }

    /// Create a commit directly from `tree` and `parents` with `message` and `identity` (FORGE-6).
    /// Its date is `timestamp`, or its newest parent's where that is later: Git walks a range
    /// by date, and stops too early at a commit older than its parents (#6223).
    pub async fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        identity: &CommitIdentity,
        timestamp: DateTime<Utc>,
    ) -> Result<String> {
        check_head(tree)?;
        let mut args = vec!["commit-tree", tree];
        for p in parents {
            check_head(p)?;
            args.push("-p");
            args.push(p);
        }
        let mut timestamp = timestamp;
        if !parents.is_empty() {
            let mut dates = vec!["show", "-s", "--no-notes", "--format=%ct"];
            dates.extend(parents);
            dates.push("--");
            for date in self.run_checked(&dates, None, None).await?.lines() {
                let date = date.parse().ok();
                let date = date.and_then(|date| DateTime::from_timestamp(date, 0));
                timestamp = timestamp.max(date.ok_or_else(|| invalid("invalid commit date"))?);
            }
        }
        // Git refuses to read a later year than 2099, though it takes a parent that has one.
        let stamp = format!("@{} +0000", timestamp.timestamp());
        let out = self
            .run_commit_tree(&args, message, identity, &stamp)
            .await?;
        let sha = out.trim().to_string();
        check_head(&sha)?;
        Ok(sha)
    }

    /// Fetch `remote_ref` with its whole history into `local_ref` (a merge needs the merge
    /// base, so never shallow): the commit fetched, or `Ok(None)` when the ref is absent.
    pub async fn fetch_ref_history(
        &self,
        endpoint: &GitEndpoint,
        remote_ref: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        self.fetch_ref(endpoint, remote_ref, local_ref, &[]).await
    }

    /// [Self::fetch_ref_history] without the history: only the files of its commit can be
    /// read. For a workspace of its own, as a shallow one proves no ancestry.
    pub(crate) async fn fetch_ref_files(
        &self,
        endpoint: &GitEndpoint,
        remote_ref: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        let shallow = ["--depth=1"];
        self.fetch_ref(endpoint, remote_ref, local_ref, &shallow)
            .await
    }

    async fn fetch_ref(
        &self,
        endpoint: &GitEndpoint,
        remote_ref: &str,
        local_ref: &str,
        options: &[&str],
    ) -> Result<Option<String>> {
        if self.remote_ref(endpoint, remote_ref).await?.is_none() {
            return Ok(None);
        }
        let refspec = format!("+{remote_ref}:{local_ref}");
        let mut args = vec!["fetch", "--quiet", "--no-tags"];
        args.extend(options);
        args.extend(["--", &endpoint.url, &refspec]);
        self.run_checked(&args, Some(endpoint), None).await?;
        self.resolve_commit(local_ref).await.map(Some)
    }

    /// The tree of merging `theirs` into `ours` (Git's `merge-tree --write-tree`), or
    /// `Ok(None)` when the two conflict.
    pub async fn merge_tree(&self, ours: &str, theirs: &str) -> Result<Option<String>> {
        self.merge(ours, theirs, false).await
    }

    /// Match the receiver and checks: a batch uses the first parent's attributes.
    pub(crate) async fn batch_tree(&self, ours: &str, theirs: &str) -> Result<Option<String>> {
        self.merge(ours, theirs, true).await
    }

    async fn merge(&self, ours: &str, theirs: &str, batch: bool) -> Result<Option<String>> {
        check_head(ours)?;
        check_head(theirs)?;
        let mut cmd = self.base_command(None)?;
        if batch {
            cmd.arg(format!("--attr-source={ours}"));
        }
        cmd.args(["merge-tree", "--write-tree", "--no-messages", ours, theirs]);
        // On conflict git lists every conflicted file; exit 0 prints only the tree id.
        let cap = StdoutLimit::Cap(MERGE_TREE_STDOUT);
        let out = self.exec_limited(cmd, None, "merge-tree", cap).await?;
        match out.status.code() {
            Some(0) => {
                let text = String::from_utf8(out.stdout)
                    .map_err(|_| invalid("git merge-tree produced non-UTF-8"))?;
                let tree = text.lines().next().unwrap_or_default().trim().to_owned();
                check_head(&tree)?;
                Ok(Some(tree))
            }
            Some(1) => Ok(None),
            _ => Err(invalid("git merge-tree failed")),
        }
    }

    /// Conditionally push `commit` to `target_ref` on `endpoint` using `--force-with-lease`.
    pub async fn push_ref(
        &self,
        endpoint: &GitEndpoint,
        commit: &str,
        target_ref: &str,
        expected_old: Option<&str>,
    ) -> Result<()> {
        match self
            .push_ref_status(endpoint, commit, target_ref, expected_old)
            .await?
        {
            PushStatus::Pushed => Ok(()),
            PushStatus::Rejected => Err(invalid("git push failed")),
        }
    }

    pub(super) async fn push_ref_status(
        &self,
        endpoint: &GitEndpoint,
        commit: &str,
        target_ref: &str,
        expected_old: Option<&str>,
    ) -> Result<PushStatus> {
        check_head(commit)?;
        let refspec = format!("{commit}:{target_ref}");
        let mut args = vec!["push", "--quiet", "--porcelain"];
        let lease;
        if let Some(old) = expected_old {
            if !old.is_empty() {
                check_head(old)?;
            }
            lease = format!("--force-with-lease={target_ref}:{old}");
            args.push(&lease);
        }
        args.push("--");
        args.push(&endpoint.url);
        args.push(&refspec);
        let mut cmd = self.base_command(Some(endpoint))?;
        cmd.env("LC_ALL", "C").args(args);
        let out = self.exec(cmd, None, "push").await?;
        if out.status.success() {
            Ok(PushStatus::Pushed)
        } else if out.status.code() == Some(1) && rejected(&out.stdout, &refspec) {
            Ok(PushStatus::Rejected)
        } else {
            Err(self.failure(endpoint, "push", &out))
        }
    }

    /// Push every `(object, ref, old)` or none, each only from its old value (empty: the
    /// ref is new), with these push options. An empty object deletes the ref.
    pub(crate) async fn push_together(
        &self,
        endpoint: &GitEndpoint,
        moves: &[(&str, &str, &str)],
        options: &[String],
    ) -> Result<Pushed> {
        let mut args = vec!["push".to_owned(), "--porcelain".into(), "--atomic".into()];
        for (object, name, old) in moves {
            if !object.is_empty() {
                check_head(object)?;
            }
            if !old.is_empty() {
                check_head(old)?;
            }
            args.push(format!("--force-with-lease={name}:{old}"));
        }
        args.extend(options.iter().map(|o| format!("--push-option={o}")));
        args.extend(["--".into(), endpoint.url.clone()]);
        args.extend(
            moves
                .iter()
                .map(|(object, name, _)| format!("{object}:{name}")),
        );
        let mut cmd = self.base_command(Some(endpoint))?;
        cmd.env("LC_ALL", "C").args(args);
        let out = self.exec(cmd, None, "push").await?;
        Ok(Pushed {
            taken: out.status.success(),
            stale: String::from_utf8_lossy(&out.stdout).contains("\t[rejected] (stale info)"),
            output: if out.status.success() {
                String::new()
            } else {
                self.failure(endpoint, "push", &out).to_string()
            },
            receiver: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// Read `full_ref` (for example `refs/heads/main`) on `endpoint` without fetching.
    pub async fn remote_ref(
        &self,
        endpoint: &GitEndpoint,
        full_ref: &str,
    ) -> Result<Option<String>> {
        let ls = self
            .run_checked(
                &["ls-remote", "--", &endpoint.url, full_ref],
                Some(endpoint),
                None,
            )
            .await?;
        parse_ls_remote_head(&ls, full_ref)
    }

    /// Every ref on `endpoint` matching `pattern` (an `ls-remote` pattern such as
    /// `refs/heads/release/candidate-*`), as `(ref, sha)`.
    pub async fn remote_refs(
        &self,
        endpoint: &GitEndpoint,
        pattern: &str,
    ) -> Result<Vec<(String, String)>> {
        self.remote_refs_of(endpoint, &[pattern]).await
    }

    /// The same for several patterns in one question. Without a pattern there is none, as Git
    /// would answer with every ref.
    pub async fn remote_refs_of(
        &self,
        endpoint: &GitEndpoint,
        patterns: &[&str],
    ) -> Result<Vec<(String, String)>> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = vec!["ls-remote", "--", &endpoint.url];
        args.extend(patterns);
        let ls = self.run_checked(&args, Some(endpoint), None).await?;
        let mut out = Vec::new();
        for line in ls.lines() {
            let Some((sha, name)) = line.trim().split_once('\t') else {
                continue;
            };
            check_head(sha.trim())?;
            out.push((name.trim().to_string(), sha.trim().to_string()));
        }
        Ok(out)
    }

    /// Delete `target_ref` on `endpoint` if it still names `expected_old`.
    pub async fn delete_ref(
        &self,
        endpoint: &GitEndpoint,
        target_ref: &str,
        expected_old: &str,
    ) -> Result<()> {
        check_head(expected_old)?;
        let lease = format!("--force-with-lease={target_ref}:{expected_old}");
        let refspec = format!(":{target_ref}");
        self.run_checked(
            &["push", "--quiet", &lease, "--", &endpoint.url, &refspec],
            Some(endpoint),
            None,
        )
        .await?;
        Ok(())
    }

    /// Commits reachable from `head` and not from `base`, as `(sha, message)`.
    /// The forge acts on a message that is not UTF-8 too, so it is read as
    /// far as it can be.
    pub async fn commit_messages(&self, base: &str, head: &str) -> Result<Vec<(String, String)>> {
        check_head(base)?;
        check_head(head)?;
        let range = format!("{base}..{head}");
        let log = self
            .run_raw_limited(
                &["log", "--topo-order", "-z", "--format=%H%n%B", &range],
                "the change's commit log",
                MOST_LIST,
            )
            .await?;
        if !log.status.success() {
            return Err(invalid("git log failed"));
        }
        let raw = String::from_utf8_lossy(&log.stdout);
        let mut out = Vec::new();
        for record in raw.split('\0') {
            if record.is_empty() {
                continue;
            }
            let (sha, msg) = record
                .split_once('\n')
                .ok_or_else(|| invalid("malformed git log commit record"))?;
            check_head(sha)?;
            out.push((sha.to_owned(), msg.trim_end_matches('\n').to_owned()));
        }
        Ok(out)
    }

    /// The first `units/<unit>/unit.toml` of a commit.
    pub async fn first_unit(&self, commit: &str) -> Result<Option<String>> {
        check_head(commit)?;
        let which = format!("units/ in {}", &commit[..12]);
        self.first_unit_in(commit, &which).await
    }

    /// [Self::first_unit], naming the tree in any inventory-size refusal.
    pub(crate) async fn first_unit_in(&self, commit: &str, which: &str) -> Result<Option<String>> {
        let units = self.unit_manifests(commit, which, &["unit.toml"]).await?;
        Ok(units
            .into_iter()
            .find(|(_, files)| files.contains("unit.toml"))
            .map(|(unit, _)| format!("units/{unit}/unit.toml")))
    }

    /// Direct directories under `units/` in `commit`, and which of `manifests` exist as
    /// non-directory entries in each. `which` names the tree if the combined inventory
    /// reads exceed [MOST_TREE].
    pub(crate) async fn unit_manifests(
        &self,
        commit: &str,
        which: &str,
        manifests: &[&str],
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        self.dir_manifests("units", commit, which, manifests).await
    }

    /// Direct directories under `libs/` in `commit`, and which of `manifests` exist as
    /// non-directory entries in each.
    pub(crate) async fn lib_manifests(
        &self,
        commit: &str,
        which: &str,
        manifests: &[&str],
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        self.dir_manifests("libs", commit, which, manifests).await
    }

    async fn dir_manifests(
        &self,
        root: &str,
        commit: &str,
        which: &str,
        manifests: &[&str],
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        check_head(commit)?;
        let mut left = MOST_TREE;
        let prefix = format!("{root}/");
        let args = ["ls-tree", "-z", "--full-tree", commit, "--", &prefix];
        let listing = self
            .run_budget(&args, None, which, MOST_TREE, &mut left)
            .await?;
        let mut dirs = BTreeMap::<String, BTreeSet<String>>::new();
        let mut queries = Vec::new();
        for (kind, oid, path) in parse_tree_entries(&listing)? {
            if kind != "tree" {
                continue;
            }
            let Some(name) = path.strip_prefix(&prefix) else {
                continue;
            };
            if name.is_empty() || name.contains('/') {
                continue;
            }
            dirs.entry(name.to_owned()).or_default();
            if name.contains('\n') {
                let args = ["ls-tree", "-z", oid];
                let entries = self
                    .run_budget(&args, None, which, MOST_TREE, &mut left)
                    .await?;
                let found = dirs.get_mut(name).expect("inserted");
                for (kind, _, entry) in parse_tree_entries(&entries)? {
                    if kind != "tree" && manifests.contains(&entry) {
                        found.insert(entry.to_owned());
                    }
                }
                continue;
            }
            for &manifest in manifests {
                let spec = format!("{commit}:{root}/{name}/{manifest}");
                queries.push((name.to_owned(), manifest, spec));
            }
        }
        if queries.is_empty() {
            return Ok(dirs);
        }
        let asked: String = queries.iter().map(|(_, _, q)| format!("{q}\n")).collect();
        let args = ["cat-file", "--batch-check=%(objecttype)"];
        let types = self
            .run_budget(&args, Some(asked.as_bytes()), which, MOST_TREE, &mut left)
            .await?;
        let lines: Vec<_> = types.split_terminator('\n').collect();
        anyhow::ensure!(lines.len() == queries.len(), "incomplete Git object types");
        for (line, (name, manifest, spec)) in lines.into_iter().zip(queries) {
            if is_manifest_type(line, &spec) {
                let found = dirs.get_mut(&name).expect("inserted");
                found.insert(manifest.to_owned());
            }
        }
        Ok(dirs)
    }

    async fn run_budget(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        which: &str,
        cap: usize,
        left: &mut usize,
    ) -> Result<String> {
        let mut cmd = self.base_command(None)?;
        cmd.args(args);
        let name = args.first().copied().unwrap_or("command");
        let out = self
            .exec_limited(cmd, stdin, name, StdoutLimit::Exact(*left))
            .await
            .map_err(|e| {
                if e.is::<TooLarge>() {
                    too_large(which, cap)
                } else {
                    e
                }
            })?;
        if !out.status.success() {
            return Err(invalid(format!("git {name} failed")));
        }
        *left -= out.stdout.len();
        String::from_utf8(out.stdout).map_err(|_| invalid("git produced non-UTF-8 output"))
    }

    /// The text of each `COMMIT:PATH`, in this order. `None`: there is no such file. All
    /// their sizes are known before git gives any of them ([small_enough]).
    pub async fn texts(&self, names: &[String]) -> Result<Vec<Option<String>>> {
        anyhow::ensure!(
            names.iter().all(|name| !name.contains('\n')),
            "invalid Git object name"
        );
        let asked: String = names.iter().map(|name| format!("{name}\n")).collect();
        let args = ["cat-file", "--batch-check=%(objecttype) %(objectsize)"];
        let sizes = self
            .run_checked(&args, None, Some(asked.as_bytes()))
            .await?;
        let batch_bytes = check_sizes(&sizes, names)?;
        let mut cmd = self.base_command(None)?;
        cmd.args(["cat-file", "--batch=%(objecttype) %(objectsize)"]);
        let out = self
            .exec_limited(
                cmd,
                Some(asked.as_bytes()),
                "cat-file",
                StdoutLimit::Exact(batch_bytes),
            )
            .await?;
        if !out.status.success() {
            return Err(invalid("git cat-file failed"));
        }
        let out =
            String::from_utf8(out.stdout).map_err(|_| invalid("git produced non-UTF-8 output"))?;
        read_batch(&out, names)
    }

    /// Run an installed program on this input, for as long as one Git command has.
    pub(crate) async fn run_program(
        &self,
        program: &Path,
        args: &[&str],
        input: &[u8],
    ) -> Result<Output> {
        let mut cmd = tokio::process::Command::new(program);
        cmd.current_dir(self.dir.path())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        exec_with_timeout(
            cmd,
            Some(input),
            "program",
            self.timeout,
            StdoutLimit::Exact(MOST_STDOUT),
        )
        .await
    }

    /// Like [Self::run_raw], with a byte limit on stdout for output that grows with a
    /// change. Exceeding `limit` returns an [Unmet](crate::standing::Unmet) on line 1.
    pub(crate) async fn run_raw_limited(
        &self,
        args: &[&str],
        what: &str,
        limit: usize,
    ) -> Result<Output> {
        let mut cmd = self.base_command(None)?;
        cmd.args(args);
        let name = args.first().copied().unwrap_or("command");
        self.exec_limited(cmd, None, name, StdoutLimit::Exact(limit))
            .await
            .map_err(|e| {
                if e.is::<TooLarge>() {
                    too_large(what, limit)
                } else {
                    e
                }
            })
    }

    /// Like [Self::run_checked], with a byte limit on stdout for output that grows with a
    /// change. Exceeding `limit` returns an [Unmet](crate::standing::Unmet) on line 1.
    pub(crate) async fn run_checked_limited(
        &self,
        args: &[&str],
        what: &str,
        limit: usize,
    ) -> Result<String> {
        let out = self.run_raw_limited(args, what, limit).await?;
        if !out.status.success() {
            return Err(invalid(format!(
                "git {} failed",
                args.first().copied().unwrap_or("command")
            )));
        }
        String::from_utf8(out.stdout).map_err(|_| invalid("git produced non-UTF-8 output"))
    }

    pub async fn run_checked(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        let out = self.run_raw(args, endpoint, stdin).await?;
        if !out.status.success() {
            let command = args.first().copied().unwrap_or("command");
            if let Some(remote) = endpoint {
                return Err(self.failure(remote, command, &out));
            }
            return Err(invalid(format!("git {command} failed")));
        }
        String::from_utf8(out.stdout).map_err(|_| invalid("git produced non-UTF-8 output"))
    }

    pub async fn run_raw(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<Output> {
        let mut cmd = self.base_command(endpoint)?;
        if endpoint.is_some() {
            cmd.env("LC_ALL", "C");
        }
        cmd.args(args);
        let name = args.first().copied().unwrap_or("command");
        self.exec(cmd, stdin, name).await
    }

    pub(crate) async fn run_commit_tree(
        &self,
        args: &[&str],
        message: &str,
        identity: &CommitIdentity,
        stamp: &str,
    ) -> Result<String> {
        let mut cmd = self.base_command(None)?;
        cmd.env("GIT_AUTHOR_NAME", &identity.name)
            .env("GIT_AUTHOR_EMAIL", &identity.email)
            .env("GIT_COMMITTER_NAME", &identity.name)
            .env("GIT_COMMITTER_EMAIL", &identity.email)
            .env("GIT_AUTHOR_DATE", stamp)
            .env("GIT_COMMITTER_DATE", stamp)
            .args(args);
        let out = self
            .exec(cmd, Some(message.as_bytes()), "commit-tree")
            .await?;
        if !out.status.success() {
            return Err(invalid("git commit-tree failed"));
        }
        String::from_utf8(out.stdout).map_err(|_| invalid("git commit-tree produced non-UTF-8"))
    }

    pub(crate) fn base_command(
        &self,
        endpoint: Option<&GitEndpoint>,
    ) -> Result<tokio::process::Command> {
        let mut cmd = tokio::process::Command::new("git");
        cmd.current_dir(self.dir.path())
            .arg("--git-dir=.")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.attributesFile=/dev/null",
                "-c",
                "credential.helper=",
                "-c",
                "commit.gpgSign=false",
                // With it `--topo-order` walks a range right whatever the dates (#6223).
                "-c",
                "fetch.writeCommitGraph=true",
            ])
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_GRAFT_FILE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_SHALLOW_FILE")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_ATTR_SOURCE")
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                self.dir.path().join("unused-global-config"),
            )
            .env("GIT_ATTR_NOSYSTEM", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ep) = endpoint
            && let GitAuth::HttpAuthHeader(header) = &ep.auth
            && let Some(origin) = http_origin(&ep.url)?
        {
            if self.landing_urls.is_some() {
                cmd.args(["-c", "http.followRedirects=false"]);
            }
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{origin}/.extraHeader"))
                .env("GIT_CONFIG_VALUE_0", format!("Authorization: {header}"));
        }
        Ok(cmd)
    }
}

/// Parse `git ls-tree -z` lines into `(kind, object, path)`.
fn parse_tree_entries(out: &str) -> Result<Vec<(&str, &str, &str)>> {
    let mut entries = Vec::new();
    for entry in out.split_terminator('\0') {
        let (meta, path) = entry
            .split_once('\t')
            .ok_or_else(|| invalid("malformed git ls-tree entry"))?;
        let mut parts = meta.split_whitespace();
        let (_, Some(kind), Some(oid), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid("malformed git ls-tree entry"));
        };
        check_head(oid)?;
        entries.push((kind, oid, path));
    }
    Ok(entries)
}

/// Whether a `cat-file --batch-check=%(objecttype)` line names an existing non-tree entry
/// (including a gitlink whose target commit is absent locally, which git reports as
/// `<object> submodule`).
fn is_manifest_type(line: &str, spec: &str) -> bool {
    matches!(line, "blob" | "commit")
        || line
            .strip_suffix(" submodule")
            .is_some_and(|head| head == spec || full_head(head))
}

#[cfg(test)]
#[test]
fn tree_entries_are_parsed_from_nul_delimited_ls_tree() {
    let oid = "a".repeat(40);
    let raw = format!("040000 tree {oid}\tunits/lander\0100644 blob {oid}\tunits/README.md\0");
    let parsed = parse_tree_entries(&raw).unwrap();
    assert_eq!(
        parsed,
        [
            ("tree", oid.as_str(), "units/lander"),
            ("blob", oid.as_str(), "units/README.md"),
        ]
    );
    assert!(parse_tree_entries("").unwrap().is_empty());
    assert!(parse_tree_entries("bad").is_err());
    assert!(parse_tree_entries("040000 tree short\tunits/x\0").is_err());

    let spec = format!("{oid}:units/demo/unit.toml");
    assert!(is_manifest_type("blob", &spec));
    assert!(is_manifest_type("commit", &spec));
    assert!(is_manifest_type(&format!("{spec} submodule"), &spec));
    assert!(is_manifest_type(&format!("{oid} submodule"), &spec));
    assert!(!is_manifest_type("tree", &spec));
    assert!(!is_manifest_type(&format!("{spec} missing"), &spec));
    assert!(!is_manifest_type(&format!("{spec} ambiguous"), &spec));
    assert!(!is_manifest_type("short submodule", &spec));
}

/// The answer of `cat-file --batch-check` with a type and a size in each line. What is no
/// file is held to the same size, as git would give that whole too. Returns the exact byte
/// length of the matching `cat-file --batch` output, bounded by [MOST_BATCH].
fn check_sizes(out: &str, names: &[String]) -> Result<usize> {
    let lines: Vec<_> = out.split_terminator('\n').collect();
    anyhow::ensure!(lines.len() == names.len(), "incomplete Git object sizes");
    let mut total = 0_usize;
    for (line, name) in lines.into_iter().zip(names) {
        let entry = if line.strip_prefix(name.as_str()) == Some(" missing") {
            line.len() + 1
        } else {
            let size = line.split_once(' ').and_then(|(_, n)| n.parse().ok());
            let size = size.ok_or_else(|| invalid("invalid Git object size"))?;
            let path = name.split_once(':').map_or(name.as_str(), |(_, path)| path);
            small_enough(path, size)?;
            line.len().saturating_add(size as usize + 2)
        };
        total = total.saturating_add(entry);
        if total > MOST_BATCH {
            return Err(too_large("the batch of files", MOST_BATCH));
        }
    }
    Ok(total)
}

#[cfg(test)]
#[test]
fn a_file_that_is_too_large_is_refused_by_its_size() {
    let names = ["a:x".to_owned(), "a:gone".into(), "a:units/y".into()];
    let sizes = |last: u64| format!("blob 4\na:gone missing\nblob {last}\n");
    let total = check_sizes(&sizes(MOST_BYTES), &names).unwrap();
    assert_eq!(total, 12 + 15 + 14 + MOST_BYTES as usize);
    let e = check_sizes(&sizes(MOST_BYTES + 1), &names).unwrap_err();
    assert!(e.is::<crate::standing::Unmet>());
    let why = "units/y has 1048577 bytes, and the lander reads 1048576 at most";
    assert_eq!(e.to_string(), why);
    let tree = format!("blob 4\na:gone missing\ntree {}\n", MOST_BYTES + 1);
    assert!(check_sizes(&tree, &names).is_err());
    for bad in [
        "",
        "blob 4\na:gone missing\n",
        "blob 4\na:gone missing\nblob\n",
    ] {
        let e = check_sizes(bad, &names).unwrap_err();
        assert!(!e.is::<crate::standing::Unmet>(), "{bad:?}");
    }

    // Aggregate batch size past MOST_BATCH fails on line 1 even when each file fits.
    let many: Vec<_> = (0..9).map(|n| format!("a:units/u{n}/tests.toml")).collect();
    let batch = format!("blob {MOST_BYTES}\n").repeat(9);
    let e = check_sizes(&batch, &many).unwrap_err();
    assert!(e.is::<crate::standing::Unmet>());
    let why = "the batch of files exceeds 8388608 bytes, and the lander reads 8388608 at most";
    assert_eq!(e.to_string(), why);
    let sure = format!("blob {MOST_BYTES}\n").repeat(SURE_BATCH);
    check_sizes(&sure, &many[..SURE_BATCH]).unwrap();
}

/// The answer of `cat-file --batch` with a type and a size in each header.
fn read_batch(out: &str, names: &[String]) -> Result<Vec<Option<String>>> {
    let bad = || invalid("incomplete Git objects");
    let mut rest = out;
    let mut texts = Vec::new();
    for name in names {
        let (header, tail) = rest.split_once('\n').ok_or_else(bad)?;
        if header.strip_prefix(name.as_str()) == Some(" missing") {
            texts.push(None);
            rest = tail;
            continue;
        }
        let size = header
            .strip_prefix("blob ")
            .and_then(|n| n.parse::<usize>().ok());
        let (text, tail) = size
            .and_then(|n| tail.split_at_checked(n))
            .ok_or_else(bad)?;
        rest = tail.strip_prefix('\n').ok_or_else(bad)?;
        texts.push(Some(text.to_owned()));
    }
    anyhow::ensure!(rest.is_empty(), "unexpected Git objects");
    Ok(texts)
}

#[cfg(test)]
#[test]
fn a_batch_has_one_whole_text_for_each_name() {
    let names = ["a:x".to_owned(), "a:gone".into(), "a:y".into()];
    let whole = "blob 4\nb\n\nc\na:gone missing\nblob 0\n\n";
    let texts = read_batch(whole, &names).unwrap();
    assert_eq!(texts, [Some("b\n\nc".into()), None, Some(String::new())]);
    for bad in [
        "",
        "blob 4\nb\n\nc\na:gone missing\n",
        "blob 9\nb\n\nc\na:gone missing\nblob 0\n\n",
        "tree 4\nb\n\nc\na:gone missing\nblob 0\n\n",
        "blob 4\nb\n\nc\na:gone missing\nblob 0\n\nmore",
    ] {
        assert!(read_batch(bad, &names).is_err(), "{bad:?}");
    }
}

enum ReadError {
    Io,
    TooLarge(usize),
}

async fn read_capped(
    pipe: impl tokio::io::AsyncRead + Unpin,
    limit: u64,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut taken = pipe.take(limit);
    taken.read_to_end(&mut out).await?;
    let mut rest = taken.into_inner();
    tokio::io::copy(&mut rest, &mut tokio::io::sink()).await?;
    Ok(out)
}

async fn read_stdout(
    pipe: impl tokio::io::AsyncRead + Unpin,
    limit: StdoutLimit,
) -> std::result::Result<Vec<u8>, ReadError> {
    match limit {
        StdoutLimit::Exact(limit) => {
            let mut out = Vec::new();
            let cap = (limit as u64).saturating_add(1);
            pipe.take(cap)
                .read_to_end(&mut out)
                .await
                .map_err(|_| ReadError::Io)?;
            if out.len() > limit {
                return Err(ReadError::TooLarge(limit));
            }
            Ok(out)
        }
        StdoutLimit::Cap(limit) => read_capped(pipe, limit).await.map_err(|_| ReadError::Io),
    }
}

/// Write stdin while draining stdout and stderr concurrently.
async fn exchange(
    stdin: Option<(impl tokio::io::AsyncWrite + Unpin, &[u8])>,
    stdout: Option<impl tokio::io::AsyncRead + Unpin>,
    stderr: Option<impl tokio::io::AsyncRead + Unpin>,
    limit: StdoutLimit,
    subcmd: &str,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let write = async move {
        if let Some((mut pipe, input)) = stdin {
            pipe.write_all(input)
                .await
                .map_err(|_| invalid(format!("writing stdin for git {subcmd} failed")))?;
            drop(pipe);
        }
        Ok::<_, anyhow::Error>(())
    };
    let read_out = async move {
        let Some(pipe) = stdout else {
            return Ok(Vec::new());
        };
        read_stdout(pipe, limit).await.map_err(|e| match e {
            ReadError::TooLarge(n) => anyhow::Error::new(TooLarge(n)),
            ReadError::Io => invalid(format!("git {subcmd} failed")),
        })
    };
    let read_err = async move {
        let Some(pipe) = stderr else {
            return Ok(Vec::new());
        };
        read_capped(pipe, MOST_STDERR)
            .await
            .map_err(|_| invalid(format!("git {subcmd} failed")))
    };
    let ((), out, err) = tokio::try_join!(write, read_out, read_err)?;
    Ok((out, err))
}

async fn timed<T>(
    timeout: Duration,
    subcmd: &str,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| invalid(format!("git {subcmd} timed out")))?
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn stalled_patch_input_is_bounded_by_the_git_deadline() {
    let (pipe, _unread) = tokio::io::duplex(1);
    let none = None::<tokio::io::DuplexStream>;
    let work = exchange(
        Some((pipe, b"patch".as_slice())),
        none,
        None::<tokio::io::DuplexStream>,
        StdoutLimit::Exact(MOST_LIST),
        "patch-id",
    );
    let err = timed(GIT_TIMEOUT, "patch-id", work).await.unwrap_err();
    assert!(err.to_string().contains("git patch-id timed out"));
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn bounded_stdout_stops_past_the_limit_and_capped_streams_drain() {
    // At the exact limit: succeeds.
    let (mut writer, reader) = tokio::io::duplex(64);
    let send = async {
        writer.write_all(&[b'x'; 16]).await.unwrap();
        drop(writer);
    };
    let recv = exchange(
        None::<(tokio::io::DuplexStream, &[u8])>,
        Some(reader),
        None::<tokio::io::DuplexStream>,
        StdoutLimit::Exact(16),
        "diff",
    );
    let ((), out) = tokio::join!(send, recv);
    assert_eq!(out.unwrap().0, [b'x'; 16]);

    // Past the limit: stops without reading the rest of a larger stream.
    let (mut writer, reader) = tokio::io::duplex(64);
    let producer = tokio::spawn(async move { writer.write_all(&[b'x'; 4096]).await });
    let err = exchange(
        None::<(tokio::io::DuplexStream, &[u8])>,
        Some(reader),
        None::<tokio::io::DuplexStream>,
        StdoutLimit::Exact(16),
        "diff",
    )
    .await
    .unwrap_err();
    assert!(err.is::<TooLarge>(), "{err}");
    assert!(producer.await.unwrap().is_err());

    // Capped stream keeps its prefix and drains the rest so the writer finishes.
    let (mut writer, reader) = tokio::io::duplex(64);
    let send = async {
        writer.write_all(&[b'y'; 4096]).await.unwrap();
        drop(writer);
    };
    let recv = exchange(
        None::<(tokio::io::DuplexStream, &[u8])>,
        Some(reader),
        None::<tokio::io::DuplexStream>,
        StdoutLimit::Cap(16),
        "merge-tree",
    );
    let ((), out) = tokio::join!(send, recv);
    assert_eq!(out.unwrap().0, [b'y'; 16]);
}

/// Every workspace Git call awaits this. The boxed process future keeps its
/// ~4.6 KiB out of each caller, whose debug poll frame copies an awaited
/// future at every await (the landing chain runs on a 2 MiB test stack).
fn exec_with_timeout<'a>(
    cmd: tokio::process::Command,
    stdin: Option<&'a [u8]>,
    subcmd: &'a str,
    timeout: Duration,
    limit: StdoutLimit,
) -> std::pin::Pin<Box<impl Future<Output = Result<Output>> + 'a>> {
    Box::pin(exec_unboxed(cmd, stdin, subcmd, timeout, limit))
}

async fn exec_unboxed(
    mut cmd: tokio::process::Command,
    stdin: Option<&[u8]>,
    subcmd: &str,
    timeout: Duration,
    limit: StdoutLimit,
) -> Result<Output> {
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd
        .spawn()
        .map_err(|_| invalid(format!("could not run git {subcmd}")))?;
    let stdin = child.stdin.take().zip(stdin);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let run = async {
        let (stdout, stderr) = match exchange(stdin, stdout, stderr, limit, subcmd).await {
            Ok(done) => done,
            Err(e) => {
                let _ = child.kill().await;
                return Err(e);
            }
        };
        let status = child
            .wait()
            .await
            .map_err(|_| invalid(format!("git {subcmd} failed")))?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    };
    timed(timeout, subcmd, run).await
}

fn http_origin(url: &str) -> Result<Option<String>> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Ok(None);
    }
    let parsed = url::Url::parse(url).map_err(|_| invalid("invalid HTTP Git endpoint URL"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| invalid("Git endpoint URL has no host"))?;
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    };
    Ok(Some(origin))
}

pub fn parse_ls_remote_head(output: &str, expected_ref: &str) -> Result<Option<String>> {
    let mut found = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((sha, reference)) = trimmed.split_once('\t') else {
            continue;
        };
        if reference.trim() == expected_ref {
            check_head(sha.trim())?;
            found = Some(sha.trim().to_string());
            break;
        }
    }
    Ok(found)
}

#[cfg(all(test, unix))]
tokio::task_local! {
    pub(crate) static COUNTING: fn(&tokio::process::Command,Option<&[u8]>,&str)->Result<Output>;
}

/// `ls-remote` without a pattern lists every ref, which can be more than is read.
#[cfg(all(test, unix))]
#[tokio::test]
async fn no_pattern_asks_the_remote_for_no_ref() {
    fn git(cmd: &tokio::process::Command, _: Option<&[u8]>, name: &str) -> Result<Output> {
        let last = cmd.as_std().get_args().last();
        let stdout = match (name, last.and_then(|arg| arg.to_str())) {
            ("ls-remote", Some("refs/pull/1/head")) => {
                format!("{}\trefs/pull/1/head\n", "a".repeat(40))
            }
            ("ls-remote", _) => return Err(TooLarge(MOST_STDOUT).into()),
            _ => String::new(),
        };
        Ok(Output {
            status: Default::default(),
            stdout: stdout.into(),
            stderr: Vec::new(),
        })
    }
    let asked = COUNTING.scope(git, async {
        let ws = GitWorkspace::new().await?;
        let forge = GitEndpoint::unauthenticated("forge");
        let one = ws.remote_refs_of(&forge, &["refs/pull/1/head"]).await?;
        assert_eq!(one, [("refs/pull/1/head".to_owned(), "a".repeat(40))]);
        ws.remote_refs_of(&forge, &[]).await
    });
    assert!(asked.await.unwrap().is_empty());
}
