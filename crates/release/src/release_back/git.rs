//! Pure Git operations for release-back (FORGE-6, FORGE-8, FORGE-16, FORGE-17).
//!
//! Every operation runs inside an isolated bare repository with ambient Git config and
//! hooks disabled so host-level URL rewrites or user credentials never cross between
//! the working fork and the public destination.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;

use chrono::{DateTime, Utc};
use hgl_ai_config::CommitIdentity;
use serde::{Deserialize, Serialize};

use super::port::BoxFuture;
use super::store::LeaseIdentity;
pub use crate::forge::git::{GitAuth, GitEndpoint};
use crate::forge::git::{GitWorkspace, parse_ls_remote_head};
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

const MAX_GITMODULES_BYTES: usize = 256 * 1024;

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
    #[cfg(not(test))]
    inner: GitWorkspace,
    #[cfg(test)]
    inner: trailer_tests::Workspace,
}

#[cfg(test)]
mod trailer_tests;

impl ReleaseWorkspace {
    /// Create and initialize a fresh bare repository inside `$TMPDIR`.
    pub async fn new() -> Result<Self> {
        Ok(Self {
            #[cfg(not(test))]
            inner: GitWorkspace::new().await?,
            #[cfg(test)]
            inner: trailer_tests::Workspace::Real(GitWorkspace::new().await?),
        })
    }

    pub fn path(&self) -> &Path {
        self.inner.path()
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
        self.inner.resolve_commit(rev).await
    }

    /// Return whether `rev` exists as a commit object in this workspace.
    pub async fn commit_exists(&self, rev: &str) -> Result<bool> {
        self.inner.commit_exists(rev).await
    }

    /// Return the tree SHA of `commit`.
    pub async fn tree_of(&self, commit: &str) -> Result<String> {
        self.inner.tree_of(commit).await
    }

    /// Return the ordered parent commit SHAs of `commit`.
    pub async fn parents_of(&self, commit: &str) -> Result<Vec<String>> {
        self.inner.parents_of(commit).await
    }

    /// Return true iff `ancestor` exists in the workspace and is an ancestor of `descendant`.
    pub async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.inner.is_ancestor(ancestor, descendant).await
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

    /// Bump checked release.toml byte for byte at this immutable fork base.
    /// Fetch history by branch so the server need not allow raw SHA fetches.
    pub(crate) async fn release_config_at_base(fork: &GitEndpoint, base: &str) -> Result<String> {
        hgl_ai_proto::check_head(base)?;
        let ws = Self::new().await?;
        let main = ws
            .fetch_branch(fork, "main", "refs/remotes/fork/main")
            .await?
            .ok_or_else(|| invalid("missing fork main for release configuration recovery"))?;
        if !ws.is_ancestor(base, &main).await? {
            return Err(invalid(
                "recorded release base is missing from the working fork",
            ));
        }
        // Match the Contents API at bump time. Git resolves links inside
        // the recorded tree and reports escaping or broken links as non-blobs.
        let spec = format!("{base}:release.toml\n");
        let info = ws
            .run_checked(
                &["cat-file", "--batch-check", "--follow-symlinks"],
                None,
                Some(spec.as_bytes()),
            )
            .await?;
        let invalid_blob = || invalid("release.toml must resolve to a blob in the recorded tree");
        let (oid, size) = info
            .trim_end()
            .split_once(" blob ")
            .ok_or_else(invalid_blob)?;
        hgl_ai_proto::check_head(oid).map_err(|_| invalid_blob())?;
        if !size
            .parse::<usize>()
            .is_ok_and(|n| n <= hgl_ai_bus::MAX_VALUE_BYTES)
        {
            return Err(invalid("invalid release.toml size at the recorded base"));
        }
        ws.run_checked(&["cat-file", "blob", oid], None, None).await
    }

    /// Parse `.gitmodules` at `commit` using Git's own config parser (`git config --blob`),
    /// returning `Ok(None)` when `.gitmodules` does not exist, `Ok(Some(map))` mapping
    /// `submodule_path -> url`, or an error when `.gitmodules` is malformed (FORGE-8).
    pub async fn read_gitmodules(&self, commit: &str) -> Result<Option<BTreeMap<String, String>>> {
        let mut workspace = self;
        read_gitmodules(commit, &mut workspace, |workspace, args| {
            Box::pin(async move {
                let out = workspace.run_raw(args, None, None).await?;
                out.status
                    .success()
                    .then_some(out.stdout)
                    .ok_or_else(|| invalid(format!("git {} failed", args[0])))
            })
        })
        .await
    }

    /// Extract all `Fork-Commit` values, including empty ones so callers can
    /// distinguish a missing trailer from a malformed or duplicate trailer.
    pub async fn fork_commit_trailers(&self, commit: &str) -> Result<Vec<String>> {
        let out = self
            .run_checked(
                &[
                    "log",
                    "-1",
                    "--format=%(trailers:key=Fork-Commit,unfold)",
                    commit,
                ],
                None,
                None,
            )
            .await?;
        // Keep the key until after discarding Git's blank log terminator.
        Ok(out
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.split_once(':')
                    .map_or("", |(_, value)| value.trim())
                    .to_owned()
            })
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
        self.inner
            .commit_tree(tree, parents, message, identity, timestamp)
            .await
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
        self.inner
            .fetch_ref_history(endpoint, remote_ref, local_ref)
            .await
    }

    /// The tree of merging `theirs` into `ours` (Git's `merge-tree --write-tree`), or
    /// `Ok(None)` when the two conflict.
    pub async fn merge_tree(&self, ours: &str, theirs: &str) -> Result<Option<String>> {
        self.inner.merge_tree(ours, theirs).await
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

    /// Read the current `refs/release/epoch` commit SHA and payload on `endpoint`.
    /// A present ref with an unreadable or invalid payload returns an error.
    pub async fn read_fork_epoch(
        &self,
        endpoint: &GitEndpoint,
    ) -> Result<Option<(String, GitReleaseEpoch)>> {
        let fetched = self
            .fetch_ref(
                endpoint,
                RELEASE_EPOCH_REF,
                "refs/remotes/fork/release-epoch",
            )
            .await?;
        read_epoch_payload(fetched, |sha| async move {
            self.read_commit_message(&sha).await
        })
        .await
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
        confirm_claim: C,
        before_snapshot: S,
        before_push: H,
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

        Self::advance_fork_epoch_inner(
            holder,
            locks,
            claim_generation,
            min_epoch,
            confirm_claim,
            before_snapshot,
            before_push,
            || self.read_fork_epoch(endpoint),
            |payload| {
                let tree = &tree;
                let epoch_id = &epoch_id;
                async move {
                    self.commit_tree(tree, &[], &payload, epoch_id, epoch_time)
                        .await
                }
            },
            |sha, expected| async move {
                self.push_ref(endpoint, &sha, RELEASE_EPOCH_REF, Some(&expected))
                    .await?;
                Ok(sha)
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn advance_fork_epoch_inner<Confirm, SnapshotHook, PushHook, Read, Commit, Push>(
        holder: &str,
        locks: &str,
        claim_generation: u64,
        min_epoch: u64,
        mut confirm_claim: impl FnMut() -> Confirm,
        mut before_snapshot: impl FnMut() -> SnapshotHook,
        mut before_push: impl FnMut() -> PushHook,
        mut read_current: impl FnMut() -> Read,
        mut commit_epoch: impl FnMut(String) -> Commit,
        mut push_epoch: impl FnMut(String, String) -> Push,
    ) -> Result<(String, u64)>
    where
        Confirm: Future<Output = Result<()>>,
        SnapshotHook: Future<Output = ()>,
        PushHook: Future<Output = ()>,
        Read: Future<Output = Result<Option<(String, GitReleaseEpoch)>>>,
        Commit: Future<Output = Result<String>>,
        Push: Future<Output = Result<String>>,
    {
        for _ in 0..8 {
            confirm_claim().await?;
            before_snapshot().await;

            let current = read_current().await?;
            if let Some((_, ref existing)) = current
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
            let current_num = current.as_ref().map_or(0, |(_, epoch)| epoch.epoch);
            let next_num = current_num.saturating_add(1).max(min_epoch.max(1));
            let payload = serde_json::to_string(&GitReleaseEpoch {
                holder: holder.to_string(),
                epoch: next_num,
                locks: locks.to_string(),
                claim_generation,
                step: "fenced".into(),
            })
            .map_err(|_| invalid("cannot encode fork release epoch"))?;
            let epoch_sha = commit_epoch(payload).await?;
            let expected_old = current.map(|(sha, _)| sha).unwrap_or_default();

            // Revalidate the transition claim (including `HGL_LOCKS` bucket identity) AFTER
            // taking the destination snapshot and BEFORE dispatching the conditional Git push,
            // so a bucket recreation between pre-check and snapshot cannot supersede a successor.
            confirm_claim().await?;
            before_push().await;

            if let Ok(epoch_sha) = push_epoch(epoch_sha, expected_old).await {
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
            if let Some((ref cur_sha, ref existing)) = current {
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

        fenced_push(
            &endpoint.url,
            commit,
            target_ref,
            expected_old,
            expected_epoch,
            &next_epoch,
            owner.epoch,
            async |args| self.run_checked(args, Some(endpoint), None).await,
            async || {
                self.fetch_ref(
                    endpoint,
                    RELEASE_EPOCH_REF,
                    "refs/remotes/fork/release-epoch",
                )
                .await
            },
        )
        .await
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
        self.inner
            .push_ref(endpoint, commit, target_ref, expected_old)
            .await
    }

    /// Read `full_ref` (for example `refs/heads/main`) on `endpoint` without fetching.
    pub async fn remote_ref(
        &self,
        endpoint: &GitEndpoint,
        full_ref: &str,
    ) -> Result<Option<String>> {
        self.inner.remote_ref(endpoint, full_ref).await
    }

    /// Every ref on `endpoint` matching `pattern` (an `ls-remote` pattern such as
    /// `refs/heads/release/candidate-*`), as `(ref, sha)`.
    pub async fn remote_refs(
        &self,
        endpoint: &GitEndpoint,
        pattern: &str,
    ) -> Result<Vec<(String, String)>> {
        self.inner.remote_refs(endpoint, pattern).await
    }

    /// Fetch `full_ref` from `endpoint` into `local_ref` when it exists (slice 4b's
    /// `refs/release/<attempt>`).
    pub async fn fetch_ref_full(
        &self,
        endpoint: &GitEndpoint,
        full_ref: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        self.inner
            .fetch_ref_history(endpoint, full_ref, local_ref)
            .await
    }

    /// Delete `target_ref` on `endpoint` if it still names `expected_old`.
    pub async fn delete_ref(
        &self,
        endpoint: &GitEndpoint,
        target_ref: &str,
        expected_old: &str,
    ) -> Result<()> {
        self.inner
            .delete_ref(endpoint, target_ref, expected_old)
            .await
    }

    async fn run_checked(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        self.inner.run_checked(args, endpoint, stdin).await
    }

    async fn run_raw(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<std::process::Output> {
        self.inner.run_raw(args, endpoint, stdin).await
    }
}

#[cfg(test)]
mod pin_metadata_tests {
    use super::*;

    const TREE: &[&str] = &[
        "ls-tree",
        "--name-only",
        "-z",
        "app-tip",
        "--",
        ".gitmodules",
    ];
    const SIZE: &[&str] = &["cat-file", "-s", "app-tip:.gitmodules"];
    const CONFIG: &[&str] = &[
        "config",
        "--blob",
        "app-tip:.gitmodules",
        "--null",
        "--list",
    ];
    const PRESENT: &[u8] = b".gitmodules\0";

    type GitReply<'a> = std::result::Result<&'a [u8], &'static str>;

    async fn scripted_read(
        steps: &[(&[&str], GitReply<'_>)],
    ) -> Result<Option<BTreeMap<String, String>>> {
        let mut steps = steps.iter();
        let result = read_gitmodules("app-tip", &mut steps, |steps, args| {
            Box::pin(async move {
                let (expected, reply) = steps.next().expect("unexpected Git command");
                assert_eq!(args, *expected);
                reply.map(<[u8]>::to_vec).map_err(invalid)
            })
        })
        .await;
        assert!(steps.next().is_none(), "script has unused Git commands");
        result
    }

    #[tokio::test]
    async fn refuses_conflicting_mappings_in_either_order() {
        let fleet = "https://fleet.invalid/dep.git";
        let external = "https://example.invalid/unrelated.git";
        for (first, second) in [(fleet, external), (external, fleet)] {
            for config in [
                format!(
                    "submodule.a.path\ndeps/dep\0submodule.a.url\n{first}\0\
                     submodule.z.path\ndeps/dep\0submodule.z.url\n{second}\0"
                ),
                format!(
                    "submodule.a.path\ndeps/dep\0submodule.a.url\n{first}\0submodule.a.url\n{second}\0"
                ),
                format!(
                    "submodule.a.path\ndeps/dep\0submodule.a.path\nother\0submodule.a.url\n{first}\0"
                ),
            ] {
                let err = scripted_read(&[
                    (TREE, Ok(PRESENT)),
                    (SIZE, Ok(b"150\n")),
                    (CONFIG, Ok(config.as_bytes())),
                ])
                .await
                .unwrap_err();
                assert!(
                    err.to_string().contains("conflicting pin metadata"),
                    "{err}"
                );
            }
        }

        let canonical = format!("submodule.a.path\ndeps/dep\0submodule.a.url\n{fleet}\0");
        let repeated =
            format!("{canonical}{canonical}submodule.z.path\ndeps/dep\0submodule.z.url\n{fleet}\0");
        for config in [canonical, repeated] {
            let pins = scripted_read(&[
                (TREE, Ok(PRESENT)),
                (SIZE, Ok(b"150\n")),
                (CONFIG, Ok(config.as_bytes())),
            ])
            .await
            .unwrap();
            assert_eq!(
                pins,
                Some(BTreeMap::from([("deps/dep".into(), fleet.into())]))
            );
        }
    }

    #[tokio::test]
    async fn only_a_successful_empty_tree_lookup_proves_absence() {
        for steps in [
            &[(TREE, Err("cannot read tree"))][..],
            &[(TREE, Ok(PRESENT)), (SIZE, Err("I/O error"))],
            &[
                (TREE, Ok(PRESENT)),
                (SIZE, Ok(b"150\n")),
                (CONFIG, Err("I/O error")),
            ],
        ] {
            let err = scripted_read(steps).await.unwrap_err();
            assert!(
                err.to_string().contains("incomplete pin inventory"),
                "{err}"
            );
        }

        assert_eq!(scripted_read(&[(TREE, Ok(b""))]).await.unwrap(), None);
        assert_eq!(
            scripted_read(&[(TREE, Ok(PRESENT)), (SIZE, Ok(b"0\n")), (CONFIG, Ok(b""))])
                .await
                .unwrap(),
            Some(BTreeMap::new())
        );
    }
}

async fn read_gitmodules<Context>(
    commit: &str,
    ctx: &mut Context,
    git: impl for<'a> Fn(&'a mut Context, &'a [&'a str]) -> BoxFuture<'a, Result<Vec<u8>>>,
) -> Result<Option<BTreeMap<String, String>>> {
    // A tree lookup can prove absence even when a listed blob cannot be read.
    let entry = git(
        ctx,
        &["ls-tree", "--name-only", "-z", commit, "--", ".gitmodules"],
    )
    .await
    .map_err(|_| invalid("FORGE-8: incomplete pin inventory — could not list .gitmodules"))?;
    match entry.as_slice() {
        b"" => return Ok(None),
        b".gitmodules\0" => {}
        _ => {
            return Err(invalid(
                "FORGE-8: incomplete pin inventory — unexpected .gitmodules tree entry",
            ));
        }
    }

    let spec = format!("{commit}:.gitmodules");
    let size_error =
        || invalid("FORGE-8: incomplete pin inventory — could not read .gitmodules size");
    let size = git(ctx, &["cat-file", "-s", &spec])
        .await
        .map_err(|_| size_error())?;
    let size = std::str::from_utf8(&size)
        .ok()
        .and_then(|size| size.trim().parse::<usize>().ok())
        .ok_or_else(size_error)?;
    if size > MAX_GITMODULES_BYTES {
        return Err(invalid("FORGE-8: .gitmodules exceeds size limit"));
    }
    let config = git(ctx, &["config", "--blob", &spec, "--null", "--list"])
        .await
        .map_err(|_| {
            invalid("FORGE-8: incomplete pin inventory — unreadable or malformed .gitmodules")
        })?;
    parse_git_config_null_submodules(&config).map(Some)
}

/// Parse NUL-delimited `git config --null --list` output into `submodule_path -> url`.
fn parse_git_config_null_submodules(config: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut entries: BTreeMap<&str, (Option<&str>, Option<&str>)> = BTreeMap::new();
    for record in config.split(|b| *b == 0) {
        let mut fields = record.splitn(2, |b| *b == b'\n');
        let key = fields.next().unwrap_or_default();
        let Some(rest) = key.strip_prefix(b"submodule.") else {
            continue;
        };
        let (name, is_path) = if let Some(name) = rest.strip_suffix(b".path") {
            (name, true)
        } else if let Some(name) = rest.strip_suffix(b".url") {
            (name, false)
        } else {
            continue;
        };
        let utf8_error = |_| invalid("FORGE-8: .gitmodules contains non-UTF-8 entry");
        let name = std::str::from_utf8(name).map_err(utf8_error)?;
        let val = std::str::from_utf8(fields.next().unwrap_or_default()).map_err(utf8_error)?;
        let (path, url) = entries.entry(name).or_default();
        let field = if is_path { path } else { url };
        if field.replace(val).is_some_and(|previous| previous != val) {
            return Err(invalid(
                "FORGE-8: conflicting pin metadata in .gitmodules — repeated path or URL key",
            ));
        }
    }
    let mut by_path = BTreeMap::new();
    for (path, url) in entries.into_values() {
        if let (Some(path), Some(url)) = (path, url)
            && !path.is_empty()
            && !url.is_empty()
            && by_path
                .insert(path.to_owned(), url.to_owned())
                .is_some_and(|previous| previous != url)
        {
            return Err(invalid(
                "FORGE-8: conflicting pin metadata in .gitmodules — different URLs for the same path",
            ));
        }
    }
    Ok(by_path)
}

async fn read_epoch_payload<Read>(
    fetched: Option<String>,
    read_message: impl FnOnce(String) -> Read,
) -> Result<Option<(String, GitReleaseEpoch)>>
where
    Read: Future<Output = Result<String>>,
{
    let Some(sha) = fetched else {
        return Ok(None);
    };
    let message = read_message(sha.clone()).await?;
    let epoch = serde_json::from_str(message.trim())
        .map_err(|_| invalid(format!("invalid payload for fork {RELEASE_EPOCH_REF}")))?;
    Ok(Some((sha, epoch)))
}

#[allow(clippy::too_many_arguments)]
async fn fenced_push(
    url: &str,
    commit: &str,
    target_ref: &str,
    expected_old: &str,
    expected_epoch: &str,
    next_epoch: &str,
    epoch: u64,
    push: impl AsyncFnOnce(&[&str]) -> Result<String>,
    read_epoch: impl AsyncFnOnce() -> Result<Option<String>>,
) -> Result<String> {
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
        url,
        target_refspec.as_str(),
        epoch_refspec.as_str(),
    ];
    match push(&args).await {
        Ok(_) => Ok(next_epoch.to_owned()),
        Err(push_err) => {
            // Distinguish ownership displacement on `refs/release/epoch` from ordinary
            // ref-lock / stale-target failures so callers get `Error::LeaseLost`.
            if let Ok(Some(cur_epoch)) = read_epoch().await
                && cur_epoch != expected_epoch
            {
                return Err(Error::LeaseLost(format!(
                    "fork {RELEASE_EPOCH_REF} moved away from epoch {} during atomic push of {target_ref}",
                    epoch
                )));
            }
            Err(push_err)
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn fork_epoch_guard_preserves_an_existing_ref_on_read_or_decode_failure() {
    use std::cell::Cell;

    let winner = GitReleaseEpoch {
        holder: "winner".into(),
        epoch: 5,
        locks: "locks-1".into(),
        claim_generation: 5,
        step: "fenced".into(),
    };
    let winner_message = serde_json::to_string(&winner).unwrap();
    let created = GitReleaseEpoch {
        holder: "stale".into(),
        epoch: 1,
        claim_generation: 4,
        ..winner
    };

    for (initial_ref, message, expected_error) in [
        (Some("E"), Err("git log failed"), "git log failed"),
        (
            Some("E"),
            Ok("invalid JSON"),
            "invalid payload for fork refs/release/epoch",
        ),
        (
            Some("E"),
            Ok(winner_message.as_str()),
            "already owned by newer claim generation 5",
        ),
        (None, Ok(""), ""),
    ] {
        let fork_ref = Cell::new(initial_ref);
        let pushes = Cell::new(0);
        let result = ReleaseWorkspace::advance_fork_epoch_inner(
            "stale",
            "locks-1",
            4,
            1,
            || async { Ok(()) },
            || async {},
            || async {},
            || async {
                read_epoch_payload(fork_ref.get().map(str::to_owned), |sha| async move {
                    assert_eq!(sha, "E");
                    message.map(str::to_owned).map_err(invalid)
                })
                .await
            },
            |payload| {
                let created = &created;
                async move {
                    assert_eq!(
                        serde_json::from_str::<GitReleaseEpoch>(&payload).unwrap(),
                        *created
                    );
                    Ok("new".into())
                }
            },
            |sha, expected| {
                assert_eq!(sha, "new");
                assert_eq!(expected, fork_ref.get().unwrap_or(""));
                pushes.set(pushes.get() + 1);
                fork_ref.set(Some("new"));
                async { Ok(sha) }
            },
        )
        .await;

        if initial_ref.is_some() {
            assert_eq!(fork_ref.get(), initial_ref);
            assert_eq!(pushes.get(), 0);
            let err = result.unwrap_err();
            assert!(err.to_string().contains(expected_error), "{err}");
            if expected_error.starts_with("already owned") {
                assert!(matches!(err, Error::LeaseLost(_)));
            }
        } else {
            assert_eq!(result.unwrap(), ("new".into(), 1));
            assert_eq!(pushes.get(), 1);
            assert_eq!(fork_ref.get(), Some("new"));
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn publication_checks_both_leases_and_distinguishes_epoch_loss() {
    for old in ["", "previous"] {
        for (ok, observed) in [
            (true, None),
            (false, None),
            (false, Some("owner")),
            (false, Some("replacement")),
        ] {
            let result = fenced_push(
                "fork",
                "new",
                "refs/heads/public",
                old,
                "owner",
                "next",
                1,
                async |args| {
                    assert_eq!(
                        args,
                        [
                            "push",
                            "--quiet",
                            "--atomic",
                            &format!("--force-with-lease=refs/heads/public:{old}"),
                            "--force-with-lease=refs/release/epoch:owner",
                            "--",
                            "fork",
                            "new:refs/heads/public",
                            "next:refs/release/epoch"
                        ]
                    );
                    if ok {
                        Ok(String::new())
                    } else {
                        Err(invalid("push failed"))
                    }
                },
                async || {
                    assert!(!ok);
                    Ok(observed.map(str::to_owned))
                },
            )
            .await;
            if ok {
                assert_eq!(result.unwrap(), "next");
            } else {
                assert_eq!(
                    matches!(result.unwrap_err(), Error::LeaseLost(_)),
                    observed == Some("replacement")
                );
            }
        }
    }
}
