//! Pure Git operations for release-back (FORGE-6, FORGE-8, FORGE-16, FORGE-17).
//!
//! Every operation runs inside an isolated bare repository with ambient Git config and
//! hooks disabled so host-level URL rewrites or user credentials never cross between
//! the working fork and the public destination.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use hgl_ai_config::CommitIdentity;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use super::store::LeaseIdentity;
use crate::{Error, Result, invalid};

/// Fork-side ownership epoch ref used to atomically fence `refs/heads/public` pushes via
/// `git push --atomic --force-with-lease=refs/release/epoch:<sha>`.
pub const RELEASE_EPOCH_REF: &str = "refs/release/epoch";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitReleaseEpoch {
    pub holder: String,
    pub epoch: u64,
    pub locks: String,
    #[serde(default)]
    pub claim_generation: u64,
    pub step: String,
}

fn epoch_commit_identity() -> CommitIdentity {
    CommitIdentity {
        name: "hgl-release-epoch".into(),
        email: "release-epoch@local".into(),
    }
}

const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_GITMODULES_BYTES: usize = 256 * 1024;

/// Provider-owned Git HTTP authentication. Credentials are passed only via scoped
/// `GIT_CONFIG_*` environment variables, never in command arguments or error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitAuth {
    None,
    /// Value for the HTTP `Authorization` header (for example `Basic ...` or `token ...`).
    HttpAuthHeader(String),
}

/// Configured Git remote endpoint returned by a forge provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitEndpoint {
    pub url: String,
    pub auth: GitAuth,
}

impl GitEndpoint {
    pub fn unauthenticated(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth: GitAuth::None,
        }
    }
}

/// Metadata for a first-parent merge commit in `M-prev..M`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCommitInfo {
    pub sha: String,
    pub subject: String,
    pub message: String,
    pub second_parent: Option<String>,
}

/// Isolated bare Git workspace used to fetch fork/public histories and build commit `R`.
pub struct ReleaseWorkspace {
    dir: tempfile::TempDir,
}

impl ReleaseWorkspace {
    /// Create and initialize a fresh bare repository inside `$TMPDIR`.
    pub async fn new() -> Result<Self> {
        let dir =
            tempfile::tempdir().map_err(|_| invalid("cannot create temporary Git workspace"))?;
        let ws = Self { dir };
        ws.run_checked(&["init", "--bare", "--quiet", "--template="], None, None)
            .await?;
        Ok(ws)
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Fetch `refs/heads/<remote_branch>` into `<local_ref>` if the branch exists.
    /// Returns `Ok(None)` when the remote repository has no such branch.
    pub async fn fetch_branch(
        &self,
        endpoint: &GitEndpoint,
        remote_branch: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        self.fetch_branch_inner(endpoint, remote_branch, local_ref, false)
            .await
    }

    /// Fetch only the tip commit (`--depth=1`) of `refs/heads/<remote_branch>` when
    /// only its tree (gitlinks and `.gitmodules`) is needed.
    pub async fn fetch_branch_shallow(
        &self,
        endpoint: &GitEndpoint,
        remote_branch: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        self.fetch_branch_inner(endpoint, remote_branch, local_ref, true)
            .await
    }

    async fn fetch_branch_inner(
        &self,
        endpoint: &GitEndpoint,
        remote_branch: &str,
        local_ref: &str,
        shallow: bool,
    ) -> Result<Option<String>> {
        let full_remote = format!("refs/heads/{remote_branch}");
        let ls = self
            .run_checked(
                &["ls-remote", "--heads", "--", &endpoint.url, &full_remote],
                Some(endpoint),
                None,
            )
            .await?;
        let Some(head) = parse_ls_remote_head(&ls, &full_remote)? else {
            return Ok(None);
        };
        let refspec = format!("+{full_remote}:{local_ref}");
        let mut args = vec!["fetch", "--quiet", "--no-tags"];
        if shallow {
            args.push("--depth=1");
        }
        args.extend(["--", &endpoint.url, &refspec]);
        self.run_checked(&args, Some(endpoint), None).await?;
        let fetched = self.resolve_commit(local_ref).await?;
        if fetched != head {
            // Re-verify the fetched tip is a valid commit; the remote may have moved
            // between ls-remote and fetch, so return the actually fetched commit.
            hgl_ai_proto::check_head(&fetched)?;
        }
        Ok(Some(fetched))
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
        hgl_ai_proto::check_head(&sha)?;
        Ok(sha)
    }

    /// Return whether `rev` exists as a commit object in this workspace.
    pub async fn commit_exists(&self, rev: &str) -> Result<bool> {
        let status = self
            .run_raw(
                &["cat-file", "-e", &format!("{rev}^{{commit}}")],
                None,
                None,
            )
            .await?;
        Ok(status.status.success())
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
        hgl_ai_proto::check_head(&sha)?;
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
        hgl_ai_proto::check_head(self_sha)?;
        let mut parents = Vec::new();
        for p in parts {
            hgl_ai_proto::check_head(p)?;
            parents.push(p.to_string());
        }
        Ok(parents)
    }

    /// Return true iff `ancestor` exists in the workspace and is an ancestor of `descendant`.
    pub async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        if !self.commit_exists(ancestor).await? || !self.commit_exists(descendant).await? {
            return Ok(false);
        }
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

    /// First-parent merge commits in `from_exclusive..to_inclusive`, oldest first.
    pub async fn first_parent_merges(
        &self,
        from_exclusive: &str,
        to_inclusive: &str,
    ) -> Result<Vec<MergeCommitInfo>> {
        let range = format!("{from_exclusive}..{to_inclusive}");
        let out = self
            .run_checked(
                &[
                    "rev-list",
                    "--first-parent",
                    "--merges",
                    "--reverse",
                    &range,
                ],
                None,
                None,
            )
            .await?;
        let mut merges = Vec::new();
        for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
            hgl_ai_proto::check_head(line)?;
            let subject = self
                .run_checked(&["log", "-1", "--format=%s", line], None, None)
                .await?
                .trim_end_matches(['\r', '\n'])
                .to_string();
            let message = self.commit_message(line).await?;
            let parents = self.parents_of(line).await?;
            let second_parent = parents.get(1).cloned();
            merges.push(MergeCommitInfo {
                sha: line.to_string(),
                subject,
                message,
                second_parent,
            });
        }
        Ok(merges)
    }

    /// Return all gitlinks (mode `160000`, type `commit`) in `commit`'s tree as `(path, sha)`.
    pub async fn gitlinks_of(&self, commit: &str) -> Result<Vec<(String, String)>> {
        let out = self
            .run_raw(&["ls-tree", "-r", "-z", commit], None, None)
            .await?;
        if !out.status.success() {
            return Err(invalid("git ls-tree failed"));
        }
        let mut links = Vec::new();
        for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let meta = std::str::from_utf8(&entry[..tab])
                .map_err(|_| invalid("git ls-tree returned non-UTF-8 metadata"))?;
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(kind), Some(sha)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if mode == "160000" && kind == "commit" {
                let path = std::str::from_utf8(&entry[tab + 1..])
                    .map_err(|_| invalid("FORGE-8: gitlink path is not valid UTF-8"))?;
                hgl_ai_proto::check_head(sha)?;
                links.push((path.to_string(), sha.to_string()));
            }
        }
        links.sort();
        Ok(links)
    }

    /// Parse `.gitmodules` at `commit` using Git's own config parser (`git config --blob`),
    /// returning `Ok(None)` when `.gitmodules` does not exist, `Ok(Some(map))` mapping
    /// `submodule_path -> url`, or an error when `.gitmodules` is malformed (FORGE-8).
    pub async fn read_gitmodules(&self, commit: &str) -> Result<Option<BTreeMap<String, String>>> {
        let spec = format!("{commit}:.gitmodules");
        let exists = self.run_raw(&["cat-file", "-e", &spec], None, None).await?;
        if !exists.status.success() {
            return Ok(None);
        }
        let size_out = self
            .run_checked(&["cat-file", "-s", &spec], None, None)
            .await?;
        let size: usize = size_out
            .trim()
            .parse()
            .map_err(|_| invalid("FORGE-8: could not read .gitmodules size"))?;
        if size > MAX_GITMODULES_BYTES {
            return Err(invalid("FORGE-8: .gitmodules exceeds size limit"));
        }
        let out = self
            .run_raw(
                &[
                    "config",
                    "--blob",
                    &spec,
                    "--null",
                    "--get-regexp",
                    r"^submodule\..*\.(path|url)$",
                ],
                None,
                None,
            )
            .await?;
        match out.status.code() {
            Some(0) => parse_git_config_null_submodules(&out.stdout).map(Some),
            Some(1) => Ok(Some(BTreeMap::new())),
            _ => Err(invalid("FORGE-8: malformed .gitmodules")),
        }
    }

    /// Extract all `Fork-Commit` trailer values from `commit` using Git's trailer parser.
    pub async fn fork_commit_trailers(&self, commit: &str) -> Result<Vec<String>> {
        let out = self
            .run_checked(
                &[
                    "log",
                    "-1",
                    "--format=%(trailers:key=Fork-Commit,valueonly,unfold)",
                    commit,
                ],
                None,
                None,
            )
            .await?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    }

    /// Read the full raw commit message of `commit`.
    pub async fn commit_message(&self, commit: &str) -> Result<String> {
        self.run_checked(&["log", "-1", "--format=%B", commit], None, None)
            .await
    }

    /// Create a commit directly from `tree` and `parents` with `message` and `identity` (FORGE-6).
    pub async fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        identity: &CommitIdentity,
        timestamp: DateTime<Utc>,
    ) -> Result<String> {
        identity.validate("release identity").map_err(invalid)?;
        hgl_ai_proto::check_head(tree)?;
        let mut args = vec!["commit-tree", tree];
        for p in parents {
            hgl_ai_proto::check_head(p)?;
            args.push("-p");
            args.push(p);
        }
        let stamp = timestamp.to_rfc3339_opts(SecondsFormat::Secs, true);
        let out = self
            .run_commit_tree(&args, message, identity, &stamp)
            .await?;
        let sha = out.trim().to_string();
        hgl_ai_proto::check_head(&sha)?;
        Ok(sha)
    }

    /// Fetch an arbitrary ref (for example `refs/release/epoch`) into `local_ref`, returning
    /// its commit SHA or `Ok(None)` if the ref does not exist on `endpoint`.
    pub async fn fetch_ref(
        &self,
        endpoint: &GitEndpoint,
        remote_ref: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        let ls = self
            .run_checked(
                &["ls-remote", "--", &endpoint.url, remote_ref],
                Some(endpoint),
                None,
            )
            .await?;
        let Some(head) = parse_ls_remote_head(&ls, remote_ref)? else {
            return Ok(None);
        };
        let refspec = format!("+{remote_ref}:{local_ref}");
        self.run_checked(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth=1",
                "--",
                &endpoint.url,
                &refspec,
            ],
            Some(endpoint),
            None,
        )
        .await?;
        let fetched = self.resolve_commit(local_ref).await?;
        if fetched != head {
            hgl_ai_proto::check_head(&fetched)?;
        }
        Ok(Some(fetched))
    }

    /// Fetch `remote_ref` with its whole history into `local_ref` (a merge needs the merge
    /// base, so never shallow): the commit fetched, or `Ok(None)` when the ref is absent.
    pub async fn fetch_ref_history(
        &self,
        endpoint: &GitEndpoint,
        remote_ref: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        if self.remote_ref(endpoint, remote_ref).await?.is_none() {
            return Ok(None);
        }
        let refspec = format!("+{remote_ref}:{local_ref}");
        self.run_checked(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--",
                &endpoint.url,
                &refspec,
            ],
            Some(endpoint),
            None,
        )
        .await?;
        self.resolve_commit(local_ref).await.map(Some)
    }

    /// The tree of merging `theirs` into `ours` (Git's `merge-tree --write-tree`), or
    /// `Ok(None)` when the two conflict.
    pub async fn merge_tree(&self, ours: &str, theirs: &str) -> Result<Option<String>> {
        hgl_ai_proto::check_head(ours)?;
        hgl_ai_proto::check_head(theirs)?;
        let out = self
            .run_raw(
                &["merge-tree", "--write-tree", "--no-messages", ours, theirs],
                None,
                None,
            )
            .await?;
        match out.status.code() {
            Some(0) => {
                let text = String::from_utf8(out.stdout)
                    .map_err(|_| invalid("git merge-tree produced non-UTF-8"))?;
                let tree = text.lines().next().unwrap_or_default().trim().to_owned();
                hgl_ai_proto::check_head(&tree)?;
                Ok(Some(tree))
            }
            Some(1) => Ok(None),
            _ => Err(invalid("git merge-tree failed")),
        }
    }

    /// Return the raw commit message of `commit`.
    pub async fn read_commit_message(&self, commit: &str) -> Result<String> {
        hgl_ai_proto::check_head(commit)?;
        self.run_checked(&["log", "-1", "--format=%B", commit], None, None)
            .await
    }

    /// Write and return Git's universal empty tree object in this isolated workspace.
    pub async fn empty_tree(&self) -> Result<String> {
        let out = self.run_checked(&["mktree"], None, Some(b"")).await?;
        let sha = out.trim().to_string();
        hgl_ai_proto::check_head(&sha)?;
        Ok(sha)
    }

    /// Read the current `refs/release/epoch` commit SHA and parsed payload on `endpoint`, if any.
    pub async fn read_fork_epoch(
        &self,
        endpoint: &GitEndpoint,
    ) -> Result<Option<(String, Option<GitReleaseEpoch>)>> {
        let Some(cur_sha) = self
            .fetch_ref(
                endpoint,
                RELEASE_EPOCH_REF,
                "refs/remotes/fork/release-epoch",
            )
            .await?
        else {
            return Ok(None);
        };
        let parsed = self
            .read_commit_message(&cur_sha)
            .await
            .ok()
            .and_then(|msg| serde_json::from_str::<GitReleaseEpoch>(msg.trim()).ok());
        Ok(Some((cur_sha, parsed)))
    }

    /// Advance `refs/release/epoch` on `endpoint` to a strictly newer monotonic epoch
    /// (`>= min_epoch` and `> current.epoch`), bound to the active transition `claim_generation`.
    ///
    /// Before EVERY attempt:
    /// - Calls `confirm_claim()` (refreshing the `HGL_LOCKS` transition claim so an expired
    ///   claim stops immediately with [`Error::LeaseLost`]).
    /// - Refuses to overwrite any `refs/release/epoch` already stamped with a newer
    ///   `claim_generation` in the same `HGL_LOCKS` bucket (or the same `claim_generation` from
    ///   another holder / already at `>= min_epoch`), preventing an expired claimant from
    ///   retrying against a successor's epoch.
    ///
    /// Returns `(installed_epoch_sha, installed_epoch_number)`.
    pub async fn advance_fork_epoch<C, CFut>(
        &self,
        endpoint: &GitEndpoint,
        holder: &str,
        locks: &str,
        claim_generation: u64,
        min_epoch: u64,
        confirm_claim: C,
    ) -> Result<(String, u64)>
    where
        C: FnMut() -> CFut,
        CFut: std::future::Future<Output = Result<()>>,
    {
        self.advance_fork_epoch_with_hook(
            endpoint,
            holder,
            locks,
            claim_generation,
            min_epoch,
            confirm_claim,
            || async {},
        )
        .await
    }

    /// Testable variant of [`Self::advance_fork_epoch`] allowing a hook immediately before each
    /// `git push --force-with-lease` so tests can pause a pending fork-epoch push past the claim TTL.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub async fn advance_fork_epoch_with_hook<C, CFut, H, HFut>(
        &self,
        endpoint: &GitEndpoint,
        holder: &str,
        locks: &str,
        claim_generation: u64,
        min_epoch: u64,
        confirm_claim: C,
        before_push: H,
    ) -> Result<(String, u64)>
    where
        C: FnMut() -> CFut,
        CFut: std::future::Future<Output = Result<()>>,
        H: FnMut() -> HFut,
        HFut: std::future::Future<Output = ()>,
    {
        self.advance_fork_epoch_with_hooks(
            endpoint,
            holder,
            locks,
            claim_generation,
            min_epoch,
            confirm_claim,
            || async {},
            before_push,
        )
        .await
    }

    /// Testable variant of [`Self::advance_fork_epoch`] exposing hooks both between the initial
    /// claim check and the destination snapshot (`before_snapshot`) and immediately before
    /// `git push --force-with-lease` (`before_push`).
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub async fn advance_fork_epoch_with_hooks<C, CFut, S, SFut, H, HFut>(
        &self,
        endpoint: &GitEndpoint,
        holder: &str,
        locks: &str,
        claim_generation: u64,
        min_epoch: u64,
        mut confirm_claim: C,
        mut before_snapshot: S,
        mut before_push: H,
    ) -> Result<(String, u64)>
    where
        C: FnMut() -> CFut,
        CFut: std::future::Future<Output = Result<()>>,
        S: FnMut() -> SFut,
        SFut: std::future::Future<Output = ()>,
        H: FnMut() -> HFut,
        HFut: std::future::Future<Output = ()>,
    {
        let tree = self.empty_tree().await?;
        let epoch_id = epoch_commit_identity();
        let epoch_time = DateTime::from_timestamp(0, 0).expect("valid unix epoch");

        for _ in 0..8 {
            confirm_claim().await?;
            before_snapshot().await;

            let current = self.read_fork_epoch(endpoint).await?;
            if let Some((_, Some(ref existing))) = current
                && existing.locks == locks
            {
                if existing.claim_generation > claim_generation {
                    return Err(Error::LeaseLost(format!(
                        "fork {RELEASE_EPOCH_REF} already owned by newer claim generation {} (ours is {claim_generation})",
                        existing.claim_generation
                    )));
                }
                if existing.claim_generation == claim_generation
                    && (existing.holder != holder || existing.epoch >= min_epoch.max(1))
                {
                    return Err(Error::LeaseLost(format!(
                        "fork {RELEASE_EPOCH_REF} already advanced at claim generation {claim_generation}"
                    )));
                }
            }
            let current_num = current
                .as_ref()
                .and_then(|(_, parsed)| parsed.as_ref().map(|e| e.epoch))
                .unwrap_or(0);
            let next_num = current_num.saturating_add(1).max(min_epoch.max(1));
            let payload = serde_json::to_string(&GitReleaseEpoch {
                holder: holder.to_string(),
                epoch: next_num,
                locks: locks.to_string(),
                claim_generation,
                step: "fenced".into(),
            })
            .map_err(|_| invalid("cannot encode fork release epoch"))?;
            let epoch_sha = self
                .commit_tree(&tree, &[], &payload, &epoch_id, epoch_time)
                .await?;
            let expected_old = current.as_ref().map(|(sha, _)| sha.as_str()).unwrap_or("");

            // Revalidate the transition claim (including `HGL_LOCKS` bucket identity) AFTER
            // taking the destination snapshot and BEFORE dispatching the conditional Git push,
            // so a bucket recreation between pre-check and snapshot cannot supersede a successor.
            confirm_claim().await?;
            before_push().await;

            if self
                .push_ref(endpoint, &epoch_sha, RELEASE_EPOCH_REF, Some(expected_old))
                .await
                .is_ok()
            {
                return Ok((epoch_sha, next_num));
            }
        }
        Err(Error::LeaseLost(format!(
            "fork {RELEASE_EPOCH_REF} moved concurrently while advancing epoch"
        )))
    }

    /// Install or verify a specific ownership epoch on `endpoint` at `refs/release/epoch`.
    ///
    /// Returns [`Error::LeaseLost`] if a newer epoch or claim generation already owns
    /// `refs/release/epoch`.
    pub async fn install_fork_epoch(
        &self,
        endpoint: &GitEndpoint,
        owner: &LeaseIdentity,
    ) -> Result<String> {
        let tree = self.empty_tree().await?;
        let epoch_id = epoch_commit_identity();
        let epoch_time = DateTime::from_timestamp(0, 0).expect("valid unix epoch");

        for _ in 0..4 {
            let current = self.read_fork_epoch(endpoint).await?;
            if let Some((ref cur_sha, Some(ref existing))) = current {
                if existing.locks == owner.locks
                    && (existing.epoch > owner.epoch
                        || existing.claim_generation > owner.claim_generation)
                {
                    return Err(Error::LeaseLost(format!(
                        "fork {RELEASE_EPOCH_REF} already advanced to epoch {} / claim {} (ours is {} / {})",
                        existing.epoch,
                        existing.claim_generation,
                        owner.epoch,
                        owner.claim_generation
                    )));
                }
                if existing.locks == owner.locks
                    && existing.epoch == owner.epoch
                    && existing.claim_generation == owner.claim_generation
                    && existing.holder == owner.holder
                {
                    return Ok(cur_sha.clone());
                }
            }

            let payload = serde_json::to_string(&GitReleaseEpoch {
                holder: owner.holder.clone(),
                epoch: owner.epoch,
                locks: owner.locks.clone(),
                claim_generation: owner.claim_generation,
                step: "fenced".into(),
            })
            .map_err(|_| invalid("cannot encode fork release epoch"))?;
            let epoch_sha = self
                .commit_tree(&tree, &[], &payload, &epoch_id, epoch_time)
                .await?;
            let expected_old = current.as_ref().map(|(sha, _)| sha.as_str()).unwrap_or("");
            if self
                .push_ref(endpoint, &epoch_sha, RELEASE_EPOCH_REF, Some(expected_old))
                .await
                .is_ok()
            {
                return Ok(epoch_sha);
            }
        }
        Err(Error::LeaseLost(format!(
            "fork {RELEASE_EPOCH_REF} moved concurrently while installing epoch {}",
            owner.epoch
        )))
    }

    /// Atomically push `commit` to `target_ref` AND advance `refs/release/epoch` from
    /// `expected_epoch` in a single `git push --atomic` transaction.
    ///
    /// If another lease holder took over and advanced `refs/release/epoch`, Git atomically
    /// rejects BOTH ref updates (leaving even an empty or unchanged `target_ref` untouched)
    /// and this returns [`Error::LeaseLost`].
    pub async fn push_ref_fenced(
        &self,
        endpoint: &GitEndpoint,
        commit: &str,
        target_ref: &str,
        expected_old: &str,
        owner: &LeaseIdentity,
        expected_epoch: &str,
    ) -> Result<String> {
        hgl_ai_proto::check_head(commit)?;
        hgl_ai_proto::check_head(expected_epoch)?;
        if !expected_old.is_empty() {
            hgl_ai_proto::check_head(expected_old)?;
        }
        let tree = self.empty_tree().await?;
        let epoch_id = epoch_commit_identity();
        let epoch_time = DateTime::from_timestamp(0, 0).expect("valid unix epoch");
        let payload = serde_json::to_string(&GitReleaseEpoch {
            holder: owner.holder.clone(),
            epoch: owner.epoch,
            locks: owner.locks.clone(),
            claim_generation: owner.claim_generation,
            step: format!("commit:{target_ref}:{commit}:{expected_epoch}"),
        })
        .map_err(|_| invalid("cannot encode fork release epoch commit"))?;
        let next_epoch = self
            .commit_tree(&tree, &[], &payload, &epoch_id, epoch_time)
            .await?;

        let target_lease = format!("--force-with-lease={target_ref}:{expected_old}");
        let epoch_lease = format!("--force-with-lease={RELEASE_EPOCH_REF}:{expected_epoch}");
        let target_refspec = format!("{commit}:{target_ref}");
        let epoch_refspec = format!("{next_epoch}:{RELEASE_EPOCH_REF}");
        let args = [
            "push",
            "--quiet",
            "--atomic",
            target_lease.as_str(),
            epoch_lease.as_str(),
            "--",
            endpoint.url.as_str(),
            target_refspec.as_str(),
            epoch_refspec.as_str(),
        ];
        match self.run_checked(&args, Some(endpoint), None).await {
            Ok(_) => Ok(next_epoch),
            Err(push_err) => {
                // Distinguish ownership displacement on `refs/release/epoch` from ordinary
                // ref-lock / stale-target failures so callers get `Error::LeaseLost`.
                if let Ok(Some(cur_epoch)) = self
                    .fetch_ref(
                        endpoint,
                        RELEASE_EPOCH_REF,
                        "refs/remotes/fork/release-epoch",
                    )
                    .await
                    && cur_epoch != expected_epoch
                {
                    return Err(Error::LeaseLost(format!(
                        "fork {RELEASE_EPOCH_REF} moved away from epoch {} during atomic push of {target_ref}",
                        owner.epoch
                    )));
                }
                Err(push_err)
            }
        }
    }

    /// Conditionally push `commit` to `target_ref` on `endpoint` using `--force-with-lease`.
    /// Never called by `--dry-run`; used by promotion (slice 4b) and local bare-repo tests.
    pub async fn push_ref(
        &self,
        endpoint: &GitEndpoint,
        commit: &str,
        target_ref: &str,
        expected_old: Option<&str>,
    ) -> Result<()> {
        hgl_ai_proto::check_head(commit)?;
        let refspec = format!("{commit}:{target_ref}");
        let mut args = vec!["push", "--quiet"];
        let lease;
        if let Some(old) = expected_old {
            if !old.is_empty() {
                hgl_ai_proto::check_head(old)?;
            }
            lease = format!("--force-with-lease={target_ref}:{old}");
            args.push(&lease);
        }
        args.push("--");
        args.push(&endpoint.url);
        args.push(&refspec);
        self.run_checked(&args, Some(endpoint), None).await?;
        Ok(())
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
        let ls = self
            .run_checked(
                &["ls-remote", "--", &endpoint.url, pattern],
                Some(endpoint),
                None,
            )
            .await?;
        let mut out = Vec::new();
        for line in ls.lines() {
            let Some((sha, name)) = line.trim().split_once('\t') else {
                continue;
            };
            hgl_ai_proto::check_head(sha.trim())?;
            out.push((name.trim().to_string(), sha.trim().to_string()));
        }
        Ok(out)
    }

    /// Fetch `full_ref` from `endpoint` into `local_ref` when it exists (slice 4b's
    /// `refs/release/<attempt>`).
    pub async fn fetch_ref_full(
        &self,
        endpoint: &GitEndpoint,
        full_ref: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        if self.remote_ref(endpoint, full_ref).await?.is_none() {
            return Ok(None);
        }
        let refspec = format!("+{full_ref}:{local_ref}");
        self.run_checked(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--",
                &endpoint.url,
                &refspec,
            ],
            Some(endpoint),
            None,
        )
        .await?;
        Ok(Some(self.resolve_commit(local_ref).await?))
    }

    /// Delete `target_ref` on `endpoint` if it still names `expected_old`.
    pub async fn delete_ref(
        &self,
        endpoint: &GitEndpoint,
        target_ref: &str,
        expected_old: &str,
    ) -> Result<()> {
        hgl_ai_proto::check_head(expected_old)?;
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

    async fn run_checked(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        let out = self.run_raw(args, endpoint, stdin).await?;
        if !out.status.success() {
            return Err(invalid(format!(
                "git {} failed",
                args.first().copied().unwrap_or("command")
            )));
        }
        String::from_utf8(out.stdout).map_err(|_| invalid("git produced non-UTF-8 output"))
    }

    async fn run_raw(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<std::process::Output> {
        let mut cmd = self.base_command(endpoint)?;
        cmd.args(args);
        exec_with_timeout(cmd, stdin, args.first().copied().unwrap_or("command")).await
    }

    async fn run_commit_tree(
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
        let out = exec_with_timeout(cmd, Some(message.as_bytes()), "commit-tree").await?;
        if !out.status.success() {
            return Err(invalid("git commit-tree failed"));
        }
        String::from_utf8(out.stdout).map_err(|_| invalid("git commit-tree produced non-UTF-8"))
    }

    fn base_command(&self, endpoint: Option<&GitEndpoint>) -> Result<tokio::process::Command> {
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
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{origin}/.extraHeader"))
                .env("GIT_CONFIG_VALUE_0", format!("Authorization: {header}"));
        }
        Ok(cmd)
    }
}

async fn exec_with_timeout(
    mut cmd: tokio::process::Command,
    stdin: Option<&[u8]>,
    subcmd: &str,
) -> Result<std::process::Output> {
    if let Some(input) = stdin {
        cmd.stdin(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|_| Error::Invalid(format!("could not run git {subcmd}")))?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(input)
                .await
                .map_err(|_| Error::Invalid(format!("writing stdin for git {subcmd} failed")))?;
        }
        tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| Error::Invalid(format!("git {subcmd} timed out")))?
            .map_err(|_| Error::Invalid(format!("git {subcmd} failed")))
    } else {
        cmd.stdin(Stdio::null());
        tokio::time::timeout(GIT_TIMEOUT, cmd.output())
            .await
            .map_err(|_| Error::Invalid(format!("git {subcmd} timed out")))?
            .map_err(|_| Error::Invalid(format!("could not run git {subcmd}")))
    }
}

fn http_origin(url: &str) -> Result<Option<String>> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Ok(None);
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid("invalid HTTP Git endpoint URL"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| invalid("Git endpoint URL has no host"))?;
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    };
    Ok(Some(origin))
}

fn parse_ls_remote_head(output: &str, expected_ref: &str) -> Result<Option<String>> {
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
            hgl_ai_proto::check_head(sha.trim())?;
            found = Some(sha.trim().to_string());
            break;
        }
    }
    Ok(found)
}

/// Parse NUL-delimited output of `git config --null --get-regexp '^submodule\..*\.(path|url)$'`
/// into a map of `submodule_path -> url`.
fn parse_git_config_null_submodules(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut entries: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = std::str::from_utf8(record)
            .map_err(|_| invalid("FORGE-8: .gitmodules contains non-UTF-8 entry"))?;
        let Some((key, val)) = text.split_once('\n') else {
            continue;
        };
        let Some(rest) = key.strip_prefix("submodule.") else {
            continue;
        };
        if let Some(name) = rest.strip_suffix(".path") {
            entries.entry(name.to_string()).or_default().0 = Some(val.to_string());
        } else if let Some(name) = rest.strip_suffix(".url") {
            entries.entry(name.to_string()).or_default().1 = Some(val.to_string());
        }
    }
    let mut by_path = BTreeMap::new();
    for (path, url) in entries.into_values() {
        if let (Some(p), Some(u)) = (path, url)
            && !p.is_empty()
            && !u.is_empty()
        {
            by_path.insert(p, u);
        }
    }
    Ok(by_path)
}
