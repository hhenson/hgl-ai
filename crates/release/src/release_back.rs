//! Release-back: build the release commit `R`, changelog manifest, pin checks, and durable
//! record for `HGL_BUILD/release-back.<repo>` (FORGE-6, FORGE-8, FORGE-16, FORGE-17; #835).
//!
//! Slice 4a implements the pure Git, result-oriented forge port, and hub-state flow with
//! `--dry-run` (no push to the public repository). Slice 4b ([`promote`], [`checks`],
//! [`public`], [`replies`]) adds candidate checks, promotion, recovery and release replies.
//! Slice 4c ([`version`]) binds a version release to R and publishes it (FORGE-17, FORGE-12).

pub mod checks;
pub mod git;
pub mod pins;
pub mod port;
pub mod promote;
pub mod public;
pub mod replies;
pub mod schedule;
pub mod store;
pub mod version;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use hgl_ai_config::{CommitIdentity, Pin};
use hgl_ai_proto::repo_key;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Result, Settings, invalid, short};
use git::{GitEndpoint, ReleaseWorkspace};
use pins::{CheckedPin, PinContext};
use port::{MergeCommitHint, ReleaseForgePort};
use store::{ReleaseStore, acquire_release_lease_waiting};

/// Maximum length of a sanitized manifest title (characters, PC-4).
pub const TITLE_MAX: usize = 200;

const LEASE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// History construction mode for a release back (FORGE-6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum History {
    /// Merge commit with parents `[P, M]`: every fork commit stays reachable.
    #[default]
    Full,
    /// Single-parent commit `[P]` with `M`'s tree.
    Squash,
}

impl History {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Squash => "squash",
        }
    }
}

impl fmt::Display for History {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for History {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "squash" => Ok(Self::Squash),
            _ => Err(format!("expected `full` or `squash`, got {s:?}")),
        }
    }
}

/// One change listed in the release manifest (FORGE-16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// First-parent merge commit SHA on the fork's `main`.
    pub merge_commit: String,
    /// Fork pull request number, when joined to a forge pull request or commit reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Sanitized single-line title with workflow-skipping markers removed.
    pub title: String,
    /// Author seats reported for this change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub author_seats: Vec<String>,
    /// Public issue numbers closed by this change (via FORGE-11 intake records).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixes_public_issues: Vec<u64>,
}

/// The changelog manifest stored with a release record (FORGE-16).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub from_fork_commit: String,
    pub to_fork_commit: String,
    pub entries: Vec<ManifestEntry>,
    /// Deduplicated, sorted public issue numbers closed across all entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixes_public_issues: Vec<u64>,
}

/// Bound version commit selected from `HGL_BUILD/bump.<repo>` (FORGE-17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionBinding {
    pub version: String,
    pub tag: String,
    pub fork_commit: String,
    pub tree: String,
}

/// Last confirmed public release recorded in `HGL_BUILD/release-back.<repo>` (§12.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmedRelease {
    /// Confirmed commit `P` on the public repository's `main`.
    pub release_commit: String,
    /// Fork commit `M-prev` released by `P` (must agree with `P`'s `Fork-Commit` trailer).
    pub fork_commit: String,
    /// Tree SHA shared by `P` and `M-prev`.
    pub tree: String,
    /// History mode used for this release.
    pub history: History,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default)]
    pub manifest: Manifest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<String>,
}

impl ConfirmedRelease {
    pub fn validate(&self) -> Result<()> {
        hgl_ai_proto::check_head(&self.release_commit)?;
        hgl_ai_proto::check_head(&self.fork_commit)?;
        hgl_ai_proto::check_head(&self.tree)?;
        Ok(())
    }
}

/// Lifecycle state of an in-flight release attempt (§12.6, slice 4b).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttemptState {
    Prepared,
    Checking,
    Promoting,
    Confirmed,
    Failed,
}

/// Durable attempt entry in `HGL_BUILD/release-back.<repo>` (§12.6 steps 3–7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAttempt {
    pub id: String,
    pub base_release: String,
    pub base_fork_commit: String,
    pub fork_commit: String,
    pub tree: String,
    pub history: History,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_commit: Option<String>,
    pub manifest: Manifest,
    pub state: AttemptState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Parents of `R` as built in step 4, kept so a restart rebuilds the same commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<String>,
    /// Message of `R` as built in step 4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Start of the create-only candidate push, journalled before sending (FORGE-9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_push_at: Option<String>,
    /// When the candidate branch was first seen at `R` on the public repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_seen_at: Option<String>,
    /// Why the attempt failed (FORGE-9), once `state` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Alert keys already raised for this attempt, so each alerts once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerted: Vec<String>,
    /// Step 7's owed steps, stored once `state` is `confirmed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed: Option<promote::OwedSteps>,
    /// FORGE-9: the required jobs, stored with the attempt so a restart judges the same ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<hgl_ai_config::ReleaseCheck>,
    /// The two release jobs, recorded before either request goes to a builder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builds: Option<crate::builds::Requests>,
}

impl ReleaseAttempt {
    pub fn validate(&self) -> Result<()> {
        hgl_ai_proto::check_head(&self.base_release)?;
        hgl_ai_proto::check_head(&self.base_fork_commit)?;
        hgl_ai_proto::check_head(&self.fork_commit)?;
        hgl_ai_proto::check_head(&self.tree)?;
        if let Some(r) = &self.release_commit {
            hgl_ai_proto::check_head(r)?;
        }
        for p in &self.parents {
            hgl_ai_proto::check_head(p)?;
        }
        promote::check_attempt_id(&self.id)?;
        Ok(())
    }
}

/// Pending move of fork `refs/heads/public` during a second cut-over step 3 (§12.8).
///
/// Persisted alongside the new baseline `B` before updating `refs/heads/public`, and cleared
/// once `refs/heads/public` reaches `B`, so a retry after an interrupted ref update finishes
/// safely while an unrelated change to `refs/heads/public` still stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPublicMove {
    /// Expected prior SHA of fork `refs/heads/public` (`None` if absent before move).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Target baseline commit `B` that `refs/heads/public` must move to.
    pub to: String,
}

impl PendingPublicMove {
    pub fn validate(&self) -> Result<()> {
        if let Some(from) = &self.from {
            hgl_ai_proto::check_head(from)?;
        }
        hgl_ai_proto::check_head(&self.to)?;
        Ok(())
    }
}

/// Durable record stored at `HGL_BUILD/release-back.<repo>` (§12.6, §12.8, no age limit).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseBackRecord {
    /// Cut-over import baseline commit `B` (§12.8). Set by step 3, restore, or legacy bootstrap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    /// Initial public release commit `P` paired with `baseline` (equal to `B` before first release).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_public: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<ConfirmedRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<ReleaseAttempt>,
    /// Set to `G` when going back closes this record (§12.8), permitting a second cut-over step 3
    /// to write a newer baseline and move fork `public`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    /// Pending fork `refs/heads/public` move persisted across a second cut-over step 3 retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_public_move: Option<PendingPublicMove>,
    /// Failed attempts within the last day (FORGE-9's hold after three).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<promote::FailedAttempt>,
    /// Release replies being reconciled (FORGE-11); they outlive the attempt that sent them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replies: Vec<replies::ReplyRecord>,
    /// Confirmed version tags handed to FORGE-12 and FORGE-17 (slice 4c consumes them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag_handoffs: Vec<promote::TagHandoff>,
    /// Record-level alert keys already raised (the FORGE-9 hold).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerted: Vec<String>,
    /// Alerts stored before they are sent; a later pass sends any a stop left behind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerts_owed: Vec<promote::OwedAlert>,
    /// The latest scheduler pass, recorded with its attempt under the release lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scheduled_pass: Option<schedule::ScheduledPass>,
}

impl ReleaseBackRecord {
    /// Construct a fresh baseline record with `B` and initial `P` both set to `commit` (§12.8).
    pub fn from_baseline(commit: impl Into<String>) -> Self {
        let sha = commit.into();
        Self {
            baseline: Some(sha.clone()),
            initial_public: Some(sha),
            confirmed: None,
            attempt: None,
            closed_at: None,
            pending_public_move: None,
            ..Self::default()
        }
    }

    /// Construct a closed record left by going back at commit `G` (§12.8).
    pub fn closed(commit: impl Into<String>) -> Self {
        Self {
            baseline: None,
            initial_public: None,
            confirmed: None,
            attempt: None,
            closed_at: Some(commit.into()),
            pending_public_move: None,
            ..Self::default()
        }
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(b) = &self.baseline {
            hgl_ai_proto::check_head(b)?;
        }
        if let Some(p) = &self.initial_public {
            hgl_ai_proto::check_head(p)?;
        }
        if let (Some(b), Some(p)) = (&self.baseline, &self.initial_public)
            && b != p
        {
            return Err(invalid(
                "release-back record baseline disagrees with initial_public",
            ));
        }
        if let Some(c) = &self.confirmed {
            c.validate()?;
        }
        if let Some(a) = &self.attempt {
            a.validate()?;
        }
        if let Some(g) = &self.closed_at {
            hgl_ai_proto::check_head(g)?;
        }
        if let Some(m) = &self.pending_public_move {
            m.validate()?;
            if self.baseline.as_deref() != Some(m.to.as_str()) {
                return Err(invalid(
                    "release-back record pending_public_move target disagrees with baseline",
                ));
            }
            if self.confirmed.is_some() || self.closed_at.is_some() {
                return Err(invalid(
                    "release-back record pending_public_move is only valid on an unconfirmed baseline",
                ));
            }
        }
        for reply in &self.replies {
            reply.validate()?;
        }
        for handoff in &self.tag_handoffs {
            handoff.validate()?;
        }
        Ok(())
    }
}

/// Outcome of evaluating §12.8's baseline table for a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineState {
    /// Resolved last confirmed or baseline public commit `P`.
    pub base_release: String,
    /// Resolved last confirmed or baseline fork commit `M-prev`.
    pub base_fork_commit: String,
    /// Baseline import commit `B`, when established.
    pub baseline: Option<String>,
    /// Record write owed by `ensure_baseline` before any ref update (create-only when `expected_revision == 0`).
    pub write_record: Option<ReleaseBackRecord>,
    /// Observed KV revision for CAS write of `write_record` / `clear_pending_record`.
    pub expected_revision: u64,
    /// Fork `refs/heads/public` update owed by `ensure_baseline`: `(expected_old, target_commit)`
    /// where `expected_old == ""` is create-only and a non-empty SHA is the conditional move from `G` to `B`.
    pub update_public: Option<(String, String)>,
    /// Record write owed AFTER `update_public` succeeds (clearing `pending_public_move`).
    pub clear_pending_record: Option<ReleaseBackRecord>,
}

/// Result of preparing a release back (printed by `--dry-run` and reused by slice 4b).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DryRunPlan {
    pub repo: String,
    pub history: History,
    pub base_release: String,
    pub base_fork_commit: String,
    pub fork_commit: String,
    pub tree: String,
    pub parents: Vec<String>,
    pub release_commit: String,
    pub attempt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<VersionBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checked_pins: Vec<CheckedPin>,
    pub manifest: Manifest,
    pub message: String,
    pub next_record: ReleaseBackRecord,
}

impl fmt::Display for DryRunPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Release-back dry run for {} ({})",
            self.repo, self.history
        )?;
        writeln!(f, "Base release (P): {}", self.base_release)?;
        writeln!(f, "Base fork (M-prev): {}", self.base_fork_commit)?;
        writeln!(f, "Target fork (M): {}", self.fork_commit)?;
        if let Some(v) = &self.version {
            writeln!(f, "Bound version: {} (tag {})", v.version, v.tag)?;
        }
        writeln!(f, "Tree: {}", self.tree)?;
        writeln!(f, "Parents: {}", self.parents.join(", "))?;
        writeln!(f, "Release commit (R): {}", self.release_commit)?;
        writeln!(f, "Attempt: {}", self.attempt_id)?;
        if !self.checked_pins.is_empty() {
            writeln!(f, "Checked pins ({}):", self.checked_pins.len())?;
            for pin in &self.checked_pins {
                writeln!(
                    f,
                    "  {} -> {}@{} (public {})",
                    pin.path,
                    pin.repo,
                    short(&pin.commit),
                    short(&pin.public_release)
                )?;
            }
        }
        writeln!(f, "Manifest changes ({}):", self.manifest.entries.len())?;
        for entry in &self.manifest.entries {
            let label = match entry.pr {
                Some(n) => format!("{}!{n}", self.repo),
                None => short(&entry.merge_commit).to_string(),
            };
            if entry.author_seats.is_empty() {
                writeln!(f, "  - {label}: {}", entry.title)?;
            } else {
                writeln!(
                    f,
                    "  - {label}: {} (seats: {})",
                    entry.title,
                    entry.author_seats.join(", ")
                )?;
            }
        }
        if !self.manifest.fixes_public_issues.is_empty() {
            let fixes: Vec<String> = self
                .manifest
                .fixes_public_issues
                .iter()
                .map(|n| format!("#{n}"))
                .collect();
            writeln!(f, "Fixes: {}", fixes.join(", "))?;
        }
        writeln!(f, "\nCommit message:\n{}", self.message.trim_end())
    }
}

/// Prepared release plan paired with the isolated Git workspace holding commit `R`.
pub struct PreparedRelease {
    pub plan: DryRunPlan,
    pub workspace: ReleaseWorkspace,
}

/// Inputs for preparing a release back.
pub struct PrepareOpts<'a> {
    pub repo: &'a str,
    pub history: History,
    pub identity: &'a CommitIdentity,
    pub now: DateTime<Utc>,
    pub branch: &'a str,
    pub fleet_repos: &'a [String],
    pub wrapper: &'a str,
    pub wrapper_pins: &'a [Pin],
    pub repo_pins: &'a BTreeMap<String, BTreeMap<String, String>>,
    pub known_owners: &'a [&'a str],
    /// Optional per-repository legacy slice 0 (#824) archive mirror URL/path (§12.8).
    pub legacy_archive: Option<&'a str>,
}

impl<'a> PrepareOpts<'a> {
    /// Build preparation options from validated fleet [`Settings`].
    pub fn from_settings(
        settings: &'a Settings,
        repo: &'a str,
        history: History,
        now: DateTime<Utc>,
        known_owners: &'a [&'a str],
        repo_pins: &'a BTreeMap<String, BTreeMap<String, String>>,
    ) -> Result<Self> {
        let identity = settings
            .release_config
            .as_ref()
            .and_then(|r| r.identity.as_ref())
            .ok_or_else(|| invalid("configure [release.identity] name and email"))?;
        identity.validate("release.identity").map_err(invalid)?;
        let legacy_archive = settings
            .release_config
            .as_ref()
            .and_then(|r| r.repos.get(&repo_key(repo)))
            .and_then(|c| c.legacy_archive.as_deref());
        Ok(Self {
            repo,
            history,
            identity,
            now,
            branch: "main",
            fleet_repos: &settings.repos,
            wrapper: &settings.wrapper,
            wrapper_pins: &settings.pins,
            repo_pins,
            known_owners,
            legacy_archive,
        })
    }
}

/// Build the per-repo pin map from `Settings` for [`PrepareOpts`].
pub fn repo_pins_from_settings(settings: &Settings) -> BTreeMap<String, BTreeMap<String, String>> {
    settings
        .release_config
        .as_ref()
        .map(|r| {
            r.repos
                .iter()
                .filter(|(_, cfg)| !cfg.pins.is_empty())
                .map(|(repo, cfg)| (repo_key(repo), cfg.pins.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Run a pure dry-run release back: reads hub state, checks pins, builds manifest and
/// commit `R` in an isolated workspace, drops the workspace, and writes nothing to Git or the hub.
pub async fn plan_dry_run(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    opts: &PrepareOpts<'_>,
) -> Result<DryRunPlan> {
    let prepared = prepare_release(fork_port, public_port, store, opts).await?;
    Ok(prepared.plan)
}

/// Prepare a release back inside an isolated Git workspace (kept alive in [`PreparedRelease`]).
///
/// Writes nothing to the fork, the public repository, or the hub store.
pub async fn prepare_release(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    opts: &PrepareOpts<'_>,
) -> Result<PreparedRelease> {
    match prepare_release_for_pass(fork_port, public_port, store, opts, false).await? {
        Preparation::Ready(prepared) => Ok(*prepared),
        Preparation::Unchanged(reason) | Preparation::RepairRequired(reason) => {
            Err(invalid(reason))
        }
    }
}

enum Preparation {
    Ready(Box<PreparedRelease>),
    Unchanged(String),
    RepairRequired(String),
}

async fn prepare_release_for_pass(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    opts: &PrepareOpts<'_>,
    scheduled: bool,
) -> Result<Preparation> {
    crate::bump::check_repo(opts.repo)?;
    opts.identity
        .validate("forge.release.identity")
        .map_err(invalid)?;
    let repo = repo_key(opts.repo);

    let ws = ReleaseWorkspace::new().await?;
    let public_ep = public_port.git_endpoint(&repo)?;
    let fork_ep = fork_port.git_endpoint(&repo)?;
    if canonical_fork_identity(&fork_ep.url)? == canonical_fork_identity(&public_ep.url)? {
        return Err(invalid(format!(
            "fork and public endpoints for {repo} must be distinct repositories"
        )));
    }

    let public_main = ws
        .fetch_branch(&public_ep, opts.branch, "refs/remotes/public/main")
        .await?
        .ok_or_else(|| {
            invalid(format!(
                "public repository for {repo} has no {} branch",
                opts.branch
            ))
        })?;
    let fork_main = ws
        .fetch_branch(&fork_ep, opts.branch, "refs/remotes/fork/main")
        .await?
        .ok_or_else(|| {
            invalid(format!(
                "fork repository for {repo} has no {} branch",
                opts.branch
            ))
        })?;

    let fork_public = ws
        .fetch_branch(&fork_ep, "public", "refs/remotes/fork/public")
        .await?;

    let existing_record = store.load_record(&repo).await?;
    let baseline_state = evaluate_baseline(
        &ws,
        &repo,
        &public_main,
        &fork_main,
        fork_public.as_deref(),
        existing_record.as_ref().map(|(r, rev)| (r, *rev)),
        opts.legacy_archive,
    )
    .await?;
    let base_release = baseline_state.base_release;
    let base_fork_commit = baseline_state.base_fork_commit;
    let preserved_baseline = baseline_state.baseline;

    let mut bump = store.load_bump(&repo).await?;
    if let Some(binding) = &bump {
        binding.check_git(&fork_ep, &public_ep)?;
        if binding.closed_unmerged(fork_port, &repo).await? {
            bump = None;
        }
    }
    let (fork_commit, version) =
        choose_target_commit(&ws, &base_fork_commit, &fork_main, bump.as_ref()).await?;

    if !ws.is_ancestor(&base_fork_commit, &fork_commit).await? {
        return Err(invalid(format!(
            "FORGE-16: M-prev ({}) is not an ancestor of M ({})",
            short(&base_fork_commit),
            short(&fork_commit)
        )));
    }
    if fork_commit == base_fork_commit {
        let repairs_reachability =
            opts.history == History::Full && !ws.is_ancestor(&fork_commit, &base_release).await?;
        if !repairs_reachability {
            return Ok(Preparation::Unchanged(format!(
                "nothing to release for {repo}: fork commit {} is already released",
                short(&fork_commit)
            )));
        }
        // A same-tip full release changes the public history selected by an earlier squash.
        // Daily passes require a fork change, so leave this history repair to an explicit command.
        if scheduled {
            return Ok(Preparation::RepairRequired(format!(
                "fork commit {} is released but unreachable from public main; \
                 run `hgl-ai gh release-back {repo} --history full` to restore reachability",
                short(&fork_commit)
            )));
        }
    }

    let pin_ctx = PinContext {
        fleet_repos: opts.fleet_repos,
        wrapper: opts.wrapper,
        wrapper_pins: opts.wrapper_pins,
        repo_pins: opts.repo_pins,
        known_owners: opts.known_owners,
        fork_port,
        public_port,
        store,
        branch: opts.branch,
    };
    let checked_pins = pins::check_pins(&repo, &fork_commit, &ws, &pin_ctx).await?;
    if opts.history == History::Squash {
        pins::check_not_pinned_for_squash(&repo, &base_release, &ws, &pin_ctx).await?;
    }

    let manifest = build_manifest(
        &repo,
        &ws,
        fork_port,
        store,
        &base_fork_commit,
        &fork_commit,
    )
    .await?;

    let attempt_id = new_attempt_id(opts.now);
    let message = render_message(
        &repo,
        opts.history,
        &fork_commit,
        &attempt_id,
        version.as_ref(),
        &manifest,
    );

    let tree = ws.tree_of(&fork_commit).await?;
    if opts.history == History::Full && base_release == fork_commit {
        return Err(invalid(format!(
            "FORGE-6: cannot build a two-parent full release when public main ({}) already equals target fork commit ({})",
            short(&base_release),
            short(&fork_commit)
        )));
    }
    let parents: Vec<String> = match opts.history {
        History::Full => vec![base_release.clone(), fork_commit.clone()],
        History::Squash => vec![base_release.clone()],
    };
    let parent_refs: Vec<&str> = parents.iter().map(String::as_str).collect();
    let release_commit = ws
        .commit_tree(&tree, &parent_refs, &message, opts.identity, opts.now)
        .await?;

    // Post-verify FORGE-6 / FORGE-16 / FORGE-17 invariants on the constructed commit R.
    if ws.tree_of(&release_commit).await? != tree {
        return Err(invalid("release commit tree does not match M's tree"));
    }
    if ws.parents_of(&release_commit).await? != parents {
        return Err(invalid("release commit parents do not match history mode"));
    }
    if ws.fork_commit_trailers(&release_commit).await? != [fork_commit.as_str()] {
        return Err(invalid(
            "release commit Fork-Commit trailer did not round-trip cleanly",
        ));
    }

    let next_record = ReleaseBackRecord {
        baseline: preserved_baseline.clone(),
        initial_public: preserved_baseline,
        confirmed: Some(ConfirmedRelease {
            release_commit: release_commit.clone(),
            fork_commit: fork_commit.clone(),
            tree: tree.clone(),
            history: opts.history,
            attempt_id: Some(attempt_id.clone()),
            tag: version.as_ref().map(|v| v.tag.clone()),
            manifest: manifest.clone(),
            confirmed_at: None,
        }),
        attempt: None,
        closed_at: None,
        pending_public_move: None,
        ..Default::default()
    };

    let plan = DryRunPlan {
        repo,
        history: opts.history,
        base_release,
        base_fork_commit,
        fork_commit,
        tree,
        parents,
        release_commit,
        attempt_id,
        version,
        checked_pins,
        manifest,
        message,
        next_record,
    };
    Ok(Preparation::Ready(Box::new(PreparedRelease {
        plan,
        workspace: ws,
    })))
}

/// Atomically execute an epoch-fenced fork `refs/heads/public` push under `lease`.
async fn push_fork_public_fenced(
    ws: &ReleaseWorkspace,
    fork_ep: &GitEndpoint,
    commit: &str,
    expected_old: &str,
    lease: &store::ReleaseLease,
    active_epoch: &mut String,
) -> Result<()> {
    let owner = lease.identity()?;
    lease.confirm("updating fork public branch").await?;
    let next_epoch = ws
        .push_ref_fenced(
            fork_ep,
            commit,
            "refs/heads/public",
            expected_old,
            &owner,
            active_epoch,
        )
        .await?;
    lease.set_fork_epoch(next_epoch.clone());
    *active_epoch = next_epoch;
    lease
        .confirm("confirming fork public branch update")
        .await?;
    Ok(())
}

/// Cut-over step 3: write the initial release baseline `B`, set initial `P = B`, and set fork
/// `refs/heads/public` to `B` under the per-repository release lease (§12.8).
///
/// Works for a fresh/scratch repository (empty record, create-only `public`), resumes cleanly if
/// interrupted between the record write and `public` creation, and starts a new baseline on a
/// closed record after going back (moving `public` only when the record is closed). Never reads
/// any legacy archive.
pub async fn write_baseline(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    repo: &str,
    branch: &str,
    commit: &str,
    holder: &str,
) -> Result<ReleaseBackRecord> {
    crate::bump::check_repo(repo)?;
    hgl_ai_proto::check_head(commit)?;
    let repo_k = repo_key(repo);
    let public_ep = public_port.git_endpoint(&repo_k)?;
    let fork_ep = fork_port.git_endpoint(&repo_k)?;
    if canonical_fork_identity(&fork_ep.url)? == canonical_fork_identity(&public_ep.url)? {
        return Err(invalid(format!(
            "fork and public endpoints for {repo_k} must be distinct repositories"
        )));
    }

    // Fence both fork `refs/release/epoch` and `HGL_BUILD/release-back-epoch.<repo>` BEFORE
    // ownership takes effect on `HGL_LOCKS`, then fetch and reconcile observed state.
    let lease =
        acquire_release_lease_waiting(store, &repo_k, holder, Some(&fork_ep), LEASE_WAIT_TIMEOUT)
            .await?;
    let outcome = async {
        let mut active_epoch = lease.fork_epoch().ok_or_else(|| {
            crate::Error::LeaseLost(format!(
                "release lease for {repo_k} lacks a pre-installed fork release epoch"
            ))
        })?;
        let ws = ReleaseWorkspace::new().await?;

        let public_main = ws
            .fetch_branch(&public_ep, branch, "refs/remotes/public/main")
            .await?
            .ok_or_else(|| {
                invalid(format!(
                    "public repository for {repo_k} has no {branch} branch"
                ))
            })?;
        let fork_main = ws
            .fetch_branch(&fork_ep, branch, "refs/remotes/fork/main")
            .await?
            .ok_or_else(|| {
                invalid(format!(
                    "fork repository for {repo_k} has no {branch} branch"
                ))
            })?;

        let fork_public = ws
            .fetch_branch(&fork_ep, "public", "refs/remotes/fork/public")
            .await?;

        if public_main != commit {
            return Err(invalid(format!(
                "FORGE-16: baseline commit {} disagrees with public {branch} ({})",
                short(commit),
                short(&public_main)
            )));
        }
        if !ws.is_ancestor(commit, &fork_main).await? {
            return Err(invalid(format!(
                "FORGE-16: baseline commit {} is not contained in fork {branch} ({})",
                short(commit),
                short(&fork_main)
            )));
        }

        let existing = store.load_record(&repo_k).await?;
        let target_record = ReleaseBackRecord::from_baseline(commit);

        match existing {
            None => {
                if let Some(pub_sha) = fork_public.as_deref()
                    && pub_sha != commit
                {
                    return Err(invalid(format!(
                        "FORGE-16: fork public branch ({}) disagrees with baseline {}; refusing to overwrite",
                        short(pub_sha),
                        short(commit)
                    )));
                }
                store
                    .save_record_fenced(&repo_k, &target_record, 0, &lease)
                    .await?;
                if fork_public.is_none() {
                    push_fork_public_fenced(
                        &ws,
                        &fork_ep,
                        commit,
                        "",
                        &lease,
                        &mut active_epoch,
                    )
                    .await?;
                }
                Ok(target_record)
            }
            Some((rec, rev)) if rec.closed_at.is_some() => {
                // Second cut-over after going back: verify `public` is at the closed commit G,
                // already at B, or absent (alerting and preserving any third value), then persist
                // the pending move alongside B before moving `public`, and clear `pending_public_move`
                // once `public` reaches B so any retry after an interrupted ref update can finish safely.
                let closed_g = rec.closed_at.as_deref().expect("checked is_some above");
                if let Some(pub_sha) = fork_public.as_deref()
                    && pub_sha != closed_g
                    && pub_sha != commit
                {
                    return Err(invalid(format!(
                        "FORGE-16: fork public branch ({}) disagrees with closed record ({}) and new baseline {}; refusing to overwrite",
                        short(pub_sha),
                        short(closed_g),
                        short(commit)
                    )));
                }
                if fork_public.as_deref() == Some(commit) {
                    store
                        .save_record_fenced(&repo_k, &target_record, rev, &lease)
                        .await?;
                    return Ok(target_record);
                }
                let mut pending_record = target_record.clone();
                pending_record.pending_public_move = Some(PendingPublicMove {
                    from: fork_public.clone(),
                    to: commit.to_string(),
                });
                let next_rev = store
                    .save_record_fenced(&repo_k, &pending_record, rev, &lease)
                    .await?;
                let expected_old = fork_public.as_deref().unwrap_or("");
                push_fork_public_fenced(
                    &ws,
                    &fork_ep,
                    commit,
                    expected_old,
                    &lease,
                    &mut active_epoch,
                )
                .await?;
                store
                    .save_record_fenced(&repo_k, &target_record, next_rev, &lease)
                    .await?;
                Ok(target_record)
            }
            Some((rec, rev))
                if rec.confirmed.is_none()
                    && rec.baseline.as_deref() == Some(commit)
                    && rec.pending_public_move.is_some() =>
            {
                let pending = rec
                    .pending_public_move
                    .as_ref()
                    .expect("checked is_some above");
                if fork_public.as_deref() == Some(commit) {
                    // Ref move already landed before the previous attempt stopped; clear pending flag.
                    store
                        .save_record_fenced(&repo_k, &target_record, rev, &lease)
                        .await?;
                    return Ok(target_record);
                }
                if fork_public == pending.from {
                    let expected_old = pending.from.as_deref().unwrap_or("");
                    push_fork_public_fenced(
                        &ws,
                        &fork_ep,
                        commit,
                        expected_old,
                        &lease,
                        &mut active_epoch,
                    )
                    .await?;
                    store
                        .save_record_fenced(&repo_k, &target_record, rev, &lease)
                        .await?;
                    return Ok(target_record);
                }
                let observed = fork_public
                    .as_deref()
                    .map(short)
                    .unwrap_or("<absent>");
                let expected = pending
                    .from
                    .as_deref()
                    .map(short)
                    .unwrap_or("<absent>");
                Err(invalid(format!(
                    "FORGE-16: fork public branch ({observed}) disagrees with pending second cut-over expected ref ({expected}) and target {}; refusing to overwrite",
                    short(commit)
                )))
            }
            Some((rec, rev))
                if rec.confirmed.is_none()
                    && rec.baseline.as_deref() == Some(commit) =>
            {
                // Idempotent resume if interrupted between record write and `public` creation.
                if let Some(pub_sha) = fork_public.as_deref()
                    && pub_sha != commit
                {
                    return Err(invalid(format!(
                        "FORGE-16: baseline {} disagrees with fork public branch ({}); refusing to overwrite",
                        short(commit),
                        short(pub_sha)
                    )));
                }
                if rec.initial_public.is_none() {
                    store
                        .save_record_fenced(&repo_k, &target_record, rev, &lease)
                        .await?;
                }
                if fork_public.is_none() {
                    push_fork_public_fenced(
                        &ws,
                        &fork_ep,
                        commit,
                        "",
                        &lease,
                        &mut active_epoch,
                    )
                    .await?;
                }
                Ok(target_record)
            }
            Some((rec, rev)) if rec.confirmed.is_none() && rec.baseline.is_none() => {
                if let Some(pub_sha) = fork_public.as_deref()
                    && pub_sha != commit
                {
                    return Err(invalid(format!(
                        "FORGE-16: fork public branch ({}) disagrees with baseline {}; refusing to overwrite",
                        short(pub_sha),
                        short(commit)
                    )));
                }
                store
                    .save_record_fenced(&repo_k, &target_record, rev, &lease)
                    .await?;
                if fork_public.is_none() {
                    push_fork_public_fenced(
                        &ws,
                        &fork_ep,
                        commit,
                        "",
                        &lease,
                        &mut active_epoch,
                    )
                    .await?;
                }
                Ok(target_record)
            }
            Some(_) => Err(invalid(format!(
                "FORGE-16: release record for {repo_k} already has a confirmed release or different unclosed baseline; refusing to overwrite"
            ))),
        }
    }
    .await;

    let _ = lease.release().await;
    outcome
}

/// Make sure of a repository's baseline under the per-repository release lease according to
/// §12.8's seven-row table (used at the start of release-back and going-back).
///
/// Persists any owed create-only record write and/or fenced fork `refs/heads/public` push,
/// stopping with an error and writing nothing on any mismatch or missing baseline evidence.
pub async fn ensure_baseline(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    repo: &str,
    branch: &str,
    legacy_archive: Option<&str>,
    holder: &str,
) -> Result<BaselineState> {
    crate::bump::check_repo(repo)?;
    let repo_k = repo_key(repo);
    let public_ep = public_port.git_endpoint(&repo_k)?;
    let fork_ep = fork_port.git_endpoint(&repo_k)?;
    if canonical_fork_identity(&fork_ep.url)? == canonical_fork_identity(&public_ep.url)? {
        return Err(invalid(format!(
            "fork and public endpoints for {repo_k} must be distinct repositories"
        )));
    }

    // Fence both fork `refs/release/epoch` and `HGL_BUILD/release-back-epoch.<repo>` BEFORE
    // ownership takes effect on `HGL_LOCKS`, then fetch and reconcile observed state.
    let lease =
        acquire_release_lease_waiting(store, &repo_k, holder, Some(&fork_ep), LEASE_WAIT_TIMEOUT)
            .await?;
    let outcome = ensure_baseline_held(
        &lease,
        fork_port,
        public_port,
        store,
        &repo_k,
        branch,
        legacy_archive,
    )
    .await;
    let _ = lease.release().await;
    outcome
}

/// [`ensure_baseline`] for a caller that already holds the release lease (§12.6 step 1).
pub(crate) async fn ensure_baseline_held(
    lease: &store::ReleaseLease,
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    repo_k: &str,
    branch: &str,
    legacy_archive: Option<&str>,
) -> Result<BaselineState> {
    let repo_k = repo_k.to_string();
    let public_ep = public_port.git_endpoint(&repo_k)?;
    let fork_ep = fork_port.git_endpoint(&repo_k)?;
    let mut active_epoch = lease.fork_epoch().ok_or_else(|| {
        crate::Error::LeaseLost(format!(
            "release lease for {repo_k} lacks a pre-installed fork release epoch"
        ))
    })?;
    {
        let ws = ReleaseWorkspace::new().await?;

        let public_main = ws
            .fetch_branch(&public_ep, branch, "refs/remotes/public/main")
            .await?
            .ok_or_else(|| {
                invalid(format!(
                    "public repository for {repo_k} has no {branch} branch"
                ))
            })?;
        let fork_main = ws
            .fetch_branch(&fork_ep, branch, "refs/remotes/fork/main")
            .await?
            .ok_or_else(|| {
                invalid(format!(
                    "fork repository for {repo_k} has no {branch} branch"
                ))
            })?;

        let fork_public = ws
            .fetch_branch(&fork_ep, "public", "refs/remotes/fork/public")
            .await?;
        let existing = store.load_record(&repo_k).await?;

        let state = evaluate_baseline(
            &ws,
            &repo_k,
            &public_main,
            &fork_main,
            fork_public.as_deref(),
            existing.as_ref().map(|(r, rev)| (r, *rev)),
            legacy_archive,
        )
        .await?;

        let mut cur_rev = state.expected_revision;
        if let Some(rec) = &state.write_record {
            cur_rev = store
                .save_record_fenced(&repo_k, rec, cur_rev, lease)
                .await?;
        }
        if let Some((expected_old, pub_commit)) = &state.update_public {
            push_fork_public_fenced(
                &ws,
                &fork_ep,
                pub_commit,
                expected_old.as_str(),
                lease,
                &mut active_epoch,
            )
            .await?;
        }
        if let Some(clear_rec) = &state.clear_pending_record {
            store
                .save_record_fenced(&repo_k, clear_rec, cur_rev, lease)
                .await?;
        }
        Ok(state)
    }
}

/// Evaluate §12.8's seven-row baseline table against observed Git refs, hub record, and optional
/// per-repository legacy archive without mutating any state.
async fn evaluate_baseline(
    ws: &ReleaseWorkspace,
    repo: &str,
    public_main: &str,
    fork_main: &str,
    fork_public: Option<&str>,
    existing: Option<(&ReleaseBackRecord, u64)>,
    legacy_archive: Option<&str>,
) -> Result<BaselineState> {
    let parse_single_trailer = |trailers: Vec<String>| -> Result<Option<String>> {
        match trailers.as_slice() {
            [] => Ok(None),
            [only] => {
                hgl_ai_proto::check_head(only).map_err(|_| {
                    invalid(format!(
                        "FORGE-16: invalid Fork-Commit trailer on public main {}",
                        short(public_main)
                    ))
                })?;
                Ok(Some(only.clone()))
            }
            _ => Err(invalid(format!(
                "FORGE-16: public main {} carries multiple Fork-Commit trailers",
                short(public_main)
            ))),
        }
    };

    if let Some((rec, _)) = existing
        && rec.closed_at.is_some()
    {
        return Err(invalid(format!(
            "FORGE-16: release record for {repo} is closed (repository went back); run cut-over step 3 baseline write before releasing back"
        )));
    }

    // Row 1: a confirmed release exists — §12.6 and FORGE-16 govern; no archive is ever read.
    if let Some((rec, rev)) = existing
        && let Some(confirmed) = rec.confirmed.as_ref()
    {
        if confirmed.release_commit != public_main {
            return Err(invalid(format!(
                "FORGE-16: public main ({}) disagrees with recorded last confirmed release ({})",
                short(public_main),
                short(&confirmed.release_commit)
            )));
        }
        let trailer_m = parse_single_trailer(ws.fork_commit_trailers(public_main).await?)?;
        match trailer_m {
            Some(ref from_trailer) => {
                if from_trailer != &confirmed.fork_commit {
                    return Err(invalid(format!(
                        "FORGE-16: release-back record M-prev ({}) disagrees with Fork-Commit trailer ({}) on {}",
                        short(&confirmed.fork_commit),
                        short(from_trailer),
                        short(public_main)
                    )));
                }
                return Ok(BaselineState {
                    base_release: public_main.to_string(),
                    base_fork_commit: from_trailer.clone(),
                    baseline: rec.baseline.clone(),
                    write_record: None,
                    expected_revision: rev,
                    update_public: None,
                    clear_pending_record: None,
                });
            }
            None => {
                if confirmed.fork_commit != public_main {
                    return Err(invalid(format!(
                        "FORGE-16: release-back record M-prev ({}) disagrees with trailerless public main ({})",
                        short(&confirmed.fork_commit),
                        short(public_main)
                    )));
                }
                if !ws.is_ancestor(public_main, fork_main).await? {
                    return Err(invalid(format!(
                        "FORGE-16: trailerless public main ({}) is not contained in fork main ({})",
                        short(public_main),
                        short(fork_main)
                    )));
                }
                return Ok(BaselineState {
                    base_release: public_main.to_string(),
                    base_fork_commit: public_main.to_string(),
                    baseline: rec.baseline.clone(),
                    write_record: None,
                    expected_revision: rev,
                    update_public: None,
                    clear_pending_record: None,
                });
            }
        }
    }

    // Rows 2, 3, 4 (plus pending second cut-over transition): baseline B recorded, no confirmed
    // release — no archive is ever read.
    if let Some((rec, rev)) = existing
        && let Some(b) = rec.baseline.as_deref()
    {
        if public_main != b {
            return Err(invalid(format!(
                "FORGE-16: public main ({}) does not match recorded baseline B ({})",
                short(public_main),
                short(b)
            )));
        }
        if !ws.is_ancestor(b, fork_main).await? {
            return Err(invalid(format!(
                "FORGE-16: recorded baseline B ({}) is not contained in fork main ({})",
                short(b),
                short(fork_main)
            )));
        }
        if let Some(pending) = rec.pending_public_move.as_ref() {
            let cleared = ReleaseBackRecord::from_baseline(b);
            if fork_public == Some(b) {
                // Interrupted after the ref write: recognize completion and clear pending state.
                return Ok(BaselineState {
                    base_release: b.to_string(),
                    base_fork_commit: b.to_string(),
                    baseline: Some(b.to_string()),
                    write_record: Some(cleared),
                    expected_revision: rev,
                    update_public: None,
                    clear_pending_record: None,
                });
            }
            if fork_public == pending.from.as_deref() {
                // Interrupted before the ref write: finish conditional move from G to B once,
                // then clear `pending_public_move`.
                let expected_old = pending.from.clone().unwrap_or_default();
                return Ok(BaselineState {
                    base_release: b.to_string(),
                    base_fork_commit: b.to_string(),
                    baseline: Some(b.to_string()),
                    write_record: None,
                    expected_revision: rev,
                    update_public: Some((expected_old, b.to_string())),
                    clear_pending_record: Some(cleared),
                });
            }
            let observed = fork_public.map(short).unwrap_or("<absent>");
            let expected = pending.from.as_deref().map(short).unwrap_or("<absent>");
            return Err(invalid(format!(
                "FORGE-16: fork public branch ({observed}) disagrees with pending second cut-over expected ref ({expected}) and target {}; refusing to overwrite",
                short(&pending.to)
            )));
        }
        let update_public = match fork_public {
            // Row 2: B without `public` -> create `public` at B (create-only).
            None => Some((String::new(), b.to_string())),
            // Row 3: B with `public` at B -> nothing to push.
            Some(pub_sha) if pub_sha == b => None,
            // Row 4: B with `public` elsewhere -> alert and stop, overwrite nothing.
            Some(pub_sha) => {
                return Err(invalid(format!(
                    "FORGE-16: baseline B ({}) disagrees with fork public branch ({}); refusing to overwrite",
                    short(b),
                    short(pub_sha)
                )));
            }
        };
        let write_record = if rec.initial_public.is_none() {
            let mut updated = rec.clone();
            updated.initial_public = Some(b.to_string());
            Some(updated)
        } else {
            None
        };
        return Ok(BaselineState {
            base_release: b.to_string(),
            base_fork_commit: b.to_string(),
            baseline: Some(b.to_string()),
            write_record,
            expected_revision: rev,
            update_public,
            clear_pending_record: None,
        });
    }

    let existing_rev = existing.map_or(0, |(_, rev)| rev);

    // Row 5: empty record with fork `public` present — restore lost the record (FORGE-15).
    // No archive is read; public main must equal fork `public`.
    //
    // Check `is_ancestor(pub_sha, fork_main)` FIRST: by FORGE-6 a current-epoch release commit
    // is never an ancestor of fork `main`, whereas a Step-3 baseline `B` always is — even after
    // a second cut-over at `B = R` where `R` carries a previous epoch's `Fork-Commit: M` trailer.
    if let Some(pub_sha) = fork_public {
        if public_main != pub_sha {
            return Err(invalid(format!(
                "FORGE-16: restore check failed — public main ({}) disagrees with fork public branch ({})",
                short(public_main),
                short(pub_sha)
            )));
        }
        if ws.is_ancestor(pub_sha, fork_main).await? {
            return Ok(BaselineState {
                base_release: pub_sha.to_string(),
                base_fork_commit: pub_sha.to_string(),
                baseline: Some(pub_sha.to_string()),
                write_record: Some(ReleaseBackRecord::from_baseline(pub_sha)),
                expected_revision: existing_rev,
                update_public: None,
                clear_pending_record: None,
            });
        }
        let trailer_m = parse_single_trailer(ws.fork_commit_trailers(public_main).await?)?;
        let Some(from_trailer) = trailer_m else {
            return Err(invalid(format!(
                "FORGE-16: restore check failed — trailerless fork public ({}) is not contained in fork main ({})",
                short(pub_sha),
                short(fork_main)
            )));
        };
        if !ws.is_ancestor(&from_trailer, fork_main).await? {
            return Err(invalid(format!(
                "FORGE-16: restore check failed — Fork-Commit trailer ({}) is not contained in fork main ({})",
                short(&from_trailer),
                short(fork_main)
            )));
        }
        let public_tree = ws.tree_of(public_main).await?;
        let fork_tree = ws.tree_of(&from_trailer).await?;
        if public_tree != fork_tree {
            return Err(invalid(format!(
                "FORGE-16: restore check failed — public main ({}) tree {} disagrees with Fork-Commit trailer ({}) tree {}",
                short(public_main),
                short(&public_tree),
                short(&from_trailer),
                short(&fork_tree)
            )));
        }
        let parents = ws.parents_of(public_main).await?;
        let history = match parents.as_slice() {
            [_p] => History::Squash,
            [p, m] if m == &from_trailer && p != m => History::Full,
            _ => {
                return Err(invalid(format!(
                    "FORGE-16: restore check failed — public main ({}) has invalid release parent layout ({} parents) for Fork-Commit trailer {}",
                    short(public_main),
                    parents.len(),
                    short(&from_trailer)
                )));
            }
        };
        let rebuilt = ReleaseBackRecord {
            baseline: None,
            initial_public: None,
            confirmed: Some(ConfirmedRelease {
                release_commit: pub_sha.to_string(),
                fork_commit: from_trailer.clone(),
                tree: public_tree,
                history,
                attempt_id: None,
                tag: None,
                manifest: Manifest::default(),
                confirmed_at: None,
            }),
            attempt: None,
            closed_at: None,
            pending_public_move: None,
            ..Default::default()
        };
        return Ok(BaselineState {
            base_release: pub_sha.to_string(),
            base_fork_commit: from_trailer,
            baseline: None,
            write_record: Some(rebuilt),
            expected_revision: existing_rev,
            update_public: None,
            clear_pending_record: None,
        });
    }

    // Row 6: empty record, fork `public` absent, and per-repo legacy archive configured (§12.8).
    if let Some(archive_url) = legacy_archive {
        let archive_ep = GitEndpoint::unauthenticated(archive_url.to_string());
        let archive_main = ws
            .fetch_branch(&archive_ep, "main", "refs/remotes/archive/main")
            .await?
            .ok_or_else(|| {
                invalid(format!(
                    "FORGE-16: legacy archive for {repo} has no refs/heads/main"
                ))
            })?;
        if !ws.is_ancestor(&archive_main, fork_main).await? {
            return Err(invalid(format!(
                "FORGE-16: legacy archive refs/heads/main ({}) is not contained in fork main ({})",
                short(&archive_main),
                short(fork_main)
            )));
        }
        if public_main != archive_main {
            return Err(invalid(format!(
                "FORGE-16: public main ({}) does not match legacy archive refs/heads/main ({})",
                short(public_main),
                short(&archive_main)
            )));
        }
        if !ws.fork_commit_trailers(public_main).await?.is_empty() {
            return Err(invalid(format!(
                "FORGE-16: legacy bootstrap refused — public main ({}) already carries a Fork-Commit trailer",
                short(public_main)
            )));
        }
        return Ok(BaselineState {
            base_release: archive_main.clone(),
            base_fork_commit: archive_main.clone(),
            baseline: Some(archive_main.clone()),
            write_record: Some(ReleaseBackRecord::from_baseline(&archive_main)),
            expected_revision: existing_rev,
            update_public: Some((String::new(), archive_main)),
            clear_pending_record: None,
        });
    }

    // Row 7: empty record, no fork `public`, and no configured legacy archive -> stop (§12.8).
    Err(invalid(format!(
        "FORGE-16: repository {repo} has no release baseline (empty record, no fork public branch, and no legacy_archive); run cut-over step 3 baseline write first"
    )))
}

/// Choose target fork commit `M`: bound unreleased version commit if present (FORGE-17), else fork `main`.
trait TargetHistory: Sync {
    fn is_ancestor(&self, from: &str, to: &str) -> impl Future<Output = Result<bool>> + Send;
    fn tree_of(&self, commit: &str) -> impl Future<Output = Result<String>> + Send;
}
impl TargetHistory for ReleaseWorkspace {
    async fn is_ancestor(&self, from: &str, to: &str) -> Result<bool> {
        ReleaseWorkspace::is_ancestor(self, from, to).await
    }
    async fn tree_of(&self, commit: &str) -> Result<String> {
        ReleaseWorkspace::tree_of(self, commit).await
    }
}

async fn choose_target_commit(
    ws: &impl TargetHistory,
    base_fork_commit: &str,
    fork_main: &str,
    bump: Option<&store::BumpBinding>,
) -> Result<(String, Option<VersionBinding>)> {
    let Some(bump) = bump else {
        return Ok((fork_main.to_string(), None));
    };
    // Keep the version bound until confirmation on public (M-prev reaches landed_m),
    // explicit completion (`done`), or owner supersession (`superseded`). A candidate R
    // stored in `release_commit` before public confirmation never lifts the bar (Finding 3).
    if bump.done || bump.superseded {
        return Ok((fork_main.to_string(), None));
    }
    let Some(landed_m) = bump.landed.as_deref() else {
        if bump.pr.is_some() {
            return Err(invalid(
                "version landing reserved; resume gh bump before releasing fork main",
            ));
        }
        return Ok((fork_main.to_string(), None));
    };

    // If the bound version commit is already released (ancestor of M-prev), the bar is lifted.
    if ws.is_ancestor(landed_m, base_fork_commit).await? {
        return Ok((fork_main.to_string(), None));
    }

    if !ws.is_ancestor(landed_m, fork_main).await? {
        return Err(invalid(format!(
            "FORGE-17: bound version commit {} for {} is not on fork main {}",
            short(landed_m),
            bump.next,
            short(fork_main)
        )));
    }
    if !ws.is_ancestor(base_fork_commit, landed_m).await? {
        return Err(invalid(format!(
            "FORGE-17: M-prev ({}) is not an ancestor of bound version commit {}",
            short(base_fork_commit),
            short(landed_m)
        )));
    }
    let tree = ws.tree_of(landed_m).await?;
    if let Some(expected_tree) = bump.tree.as_deref()
        && expected_tree != tree
    {
        return Err(invalid(format!(
            "FORGE-17: bound version commit {} tree ({}) disagrees with recorded tree ({})",
            short(landed_m),
            short(&tree),
            short(expected_tree)
        )));
    }
    Ok((
        landed_m.to_string(),
        Some(VersionBinding {
            version: bump.next.clone(),
            tag: bump.tag.clone(),
            fork_commit: landed_m.to_string(),
            tree,
        }),
    ))
}

/// Build the release manifest from first-parent merges in `M-prev..M` (FORGE-16).
async fn build_manifest(
    repo: &str,
    ws: &ReleaseWorkspace,
    fork_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    from_fork_commit: &str,
    to_fork_commit: &str,
) -> Result<Manifest> {
    let merges = ws
        .first_parent_merges(from_fork_commit, to_fork_commit)
        .await?;
    let hints: Vec<MergeCommitHint> = merges
        .iter()
        .map(|m| MergeCommitHint {
            sha: m.sha.clone(),
            subject: m.subject.clone(),
            message: m.message.clone(),
        })
        .collect();
    let prs = fork_port.merged_pull_requests(repo, &hints).await?;

    let intake = store.load_intake(repo).await?;
    let repo_k = repo_key(repo);
    let mut forge_to_public: BTreeMap<(String, u64), BTreeSet<u64>> = BTreeMap::new();
    for rec in intake {
        if rec.is_issue
            && repo_key(&rec.repo) == repo_k
            && let Some(forge_num) = rec.forge_number
        {
            forge_to_public
                .entry((repo_key(&rec.repo), forge_num))
                .or_default()
                .insert(rec.public_number);
        }
    }

    let mut entries = Vec::with_capacity(merges.len());
    let mut all_fixes = BTreeSet::new();

    for merge in merges {
        let Some(pr) = prs.get(&merge.sha) else {
            return Err(invalid(format!(
                "forge port returned incomplete metadata: missing merge commit {}",
                short(&merge.sha)
            )));
        };
        let title = clean_title(&pr.title);
        let mut entry_fixes = BTreeSet::new();
        for forge_issue in &pr.closes_issues {
            // Only join issues belonging to this repository (and matching owner when qualified).
            let owner_matches = match forge_issue.owner.as_deref() {
                None => true,
                Some(ref_owner) => pr
                    .owner
                    .as_deref()
                    .is_some_and(|pr_owner| pr_owner.eq_ignore_ascii_case(ref_owner)),
            };
            if owner_matches
                && repo_key(&forge_issue.repo) == repo_k
                && let Some(public_nums) =
                    forge_to_public.get(&(repo_k.clone(), forge_issue.number))
            {
                entry_fixes.extend(public_nums.iter().copied());
            }
        }
        all_fixes.extend(entry_fixes.iter().copied());
        entries.push(ManifestEntry {
            merge_commit: merge.sha,
            pr: pr.number,
            title,
            author_seats: pr.author_seats.clone(),
            fixes_public_issues: entry_fixes.into_iter().collect(),
        });
    }

    Ok(Manifest {
        from_fork_commit: from_fork_commit.to_string(),
        to_fork_commit: to_fork_commit.to_string(),
        entries,
        fixes_public_issues: all_fixes.into_iter().collect(),
    })
}

/// Clean an untrusted title for inclusion in a release commit message (FORGE-16, FORGE-9, PC-4).
///
/// Removes workflow-skipping tokens (`[skip ci]` and its variants, `skip-checks:` trailers),
/// flattens control characters and newlines so titles cannot forge trailers, collapses
/// whitespace, and bounds length.
pub fn clean_title(raw: &str) -> String {
    static SKIP_BRACKET: OnceLock<Regex> = OnceLock::new();
    static SKIP_CHECKS: OnceLock<Regex> = OnceLock::new();
    let skip_bracket = SKIP_BRACKET.get_or_init(|| {
        Regex::new(r"(?i)\[\s*(?:skip[\s_-]*ci|ci[\s_-]*skip|no[\s_-]*ci|skip[\s_-]*actions|actions[\s_-]*skip)\s*\]")
            .expect("valid regex")
    });
    let skip_checks = SKIP_CHECKS
        .get_or_init(|| Regex::new(r"(?i)\bskip-checks\s*:\s*\S*").expect("valid regex"));

    let flattened: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let without_brackets = skip_bracket.replace_all(&flattened, " ");
    let without_checks = skip_checks.replace_all(&without_brackets, " ");
    let collapsed: String = without_checks
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let bounded: String = collapsed.chars().take(TITLE_MAX).collect();
    let trimmed = bounded.trim();
    if trimmed.is_empty() {
        "(untitled)".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Render the release commit message with manifest, `Fixes` lines, and Git trailers
/// (`Fork-Commit`, `Release-Attempt`, and optional `Release-Version`).
pub fn render_message(
    repo: &str,
    history: History,
    fork_commit: &str,
    attempt_id: &str,
    version: Option<&VersionBinding>,
    manifest: &Manifest,
) -> String {
    let mut out = String::new();
    match version {
        Some(v) => out.push_str(&format!(
            "Release {repo} {} ({history}) at {}\n",
            v.version,
            short(fork_commit)
        )),
        None => out.push_str(&format!(
            "Release {repo} ({history}) at {}\n",
            short(fork_commit)
        )),
    }

    if !manifest.entries.is_empty() {
        out.push('\n');
        for entry in &manifest.entries {
            // FORGE-11: reference fork items as `<repo>!<n>`, never bare `#<n>`.
            let item = match entry.pr {
                Some(n) => format!("{repo}!{n}"),
                None => short(&entry.merge_commit).to_string(),
            };
            let title = neutralize_bare_issue_refs(repo, &clean_title(&entry.title));
            let safe_seats: Vec<&str> = entry
                .author_seats
                .iter()
                .map(String::as_str)
                .filter(|s| {
                    !s.is_empty()
                        && s.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                })
                .collect();
            if safe_seats.is_empty() {
                out.push_str(&format!("- {item}: {title}\n"));
            } else {
                out.push_str(&format!(
                    "- {item}: {title} (seats: {})\n",
                    safe_seats.join(", ")
                ));
            }
        }
    }

    if !manifest.fixes_public_issues.is_empty() {
        out.push('\n');
        for issue in &manifest.fixes_public_issues {
            out.push_str(&format!("Fixes #{issue}\n"));
        }
    }

    // Final trailer block parsed by Git (`%(trailers:...)`).
    out.push('\n');
    out.push_str(&format!("Fork-Commit: {fork_commit}\n"));
    out.push_str(&format!("Release-Attempt: {attempt_id}\n"));
    if let Some(v) = version {
        out.push_str(&format!("Release-Version: {}\n", v.version));
    }
    out
}

/// Derive a transport-specific, credential-free canonical repository identifier for fork
/// lease bindings and fork-vs-public distinctness checks.
///
/// - Rejects embedded URL credentials/userinfo, query parameters, fragments, and ambiguous
///   relative or dot-segment URLs BEFORE mutating any lock or epoch.
/// - Preserves exact repository path case, `.git` suffixes, significant local whitespace,
///   and SSH absolute (`ssh://` prefix) vs home-relative (`ssh-rel://` prefix) path roots.
/// - Validates the resulting identifier with [`hgl_ai_bus::validate_fork_binding`] so both
///   the fork Git boundary and the durable `HGL_BUILD` boundary enforce the exact same rule
///   before advancing either epoch.
pub(crate) fn canonical_fork_identity(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(invalid(
            "FORGE-16: repository endpoint must be non-empty without control characters",
        ));
    }
    let canonical = if let Some(scheme_end) = raw.find("://") {
        if raw.trim() != raw {
            return Err(invalid(
                "FORGE-16: repository URL must not have leading or trailing whitespace",
            ));
        }
        if raw.contains('\\') {
            return Err(invalid(
                "FORGE-16: repository URL must not contain backslashes",
            ));
        }
        let parsed = reqwest::Url::parse(raw)
            .map_err(|_| invalid("FORGE-16: repository endpoint is not a valid URL"))?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(invalid(
                "FORGE-16: repository endpoint must not embed credentials or userinfo in the URL",
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(invalid(
                "FORGE-16: repository endpoint must not contain a URL query or fragment",
            ));
        }
        match parsed.scheme() {
            "file" => {
                if parsed.host_str().is_some_and(|h| !h.is_empty()) {
                    return Err(invalid(
                        "FORGE-16: file:// repository endpoint must reference a local path without a host",
                    ));
                }
                // Inspect the raw `file://` path BEFORE `Url::parse` lexically collapses `.` / `..`
                // segments or decodes encoded separators (`%5c`, `%2f`, `%00`) differently from
                // Git's POSIX file transport.
                let raw_path = &raw[scheme_end + 3..];
                let raw_path_lc = raw_path.to_ascii_lowercase();
                if !raw_path.starts_with('/')
                    || raw_path.contains("//")
                    || raw_path_lc.contains("%5c")
                    || raw_path_lc.contains("%2f")
                    || raw_path_lc.contains("%00")
                    || has_raw_or_encoded_dot_segment(raw_path)
                {
                    return Err(invalid(
                        "FORGE-16: file:// repository URL must not contain dot segments, empty segments, or encoded separators",
                    ));
                }
                let path = parsed
                    .to_file_path()
                    .map_err(|_| invalid("FORGE-16: invalid file:// repository endpoint path"))?;
                canonical_local_path(&path)?
            }
            scheme @ ("http" | "https" | "ssh" | "git") => {
                if matches!(scheme, "ssh" | "git") && raw.contains('%') {
                    return Err(invalid(
                        "FORGE-16: ssh:// and git:// repository URLs must not contain percent-encoding",
                    ));
                }
                let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
                    return Err(invalid("FORGE-16: repository URL must include a host"));
                };
                // Inspect raw path before `Url::parse` collapses `.` or `..` segments away.
                let after_scheme = &raw[scheme_end + 3..];
                let raw_path = after_scheme
                    .find('/')
                    .map(|i| &after_scheme[i..])
                    .unwrap_or("");
                if raw_path.is_empty()
                    || raw_path == "/"
                    || raw_path.contains("//")
                    || has_raw_or_encoded_dot_segment(raw_path)
                {
                    return Err(invalid(
                        "FORGE-16: repository URL has an empty or ambiguous repository path",
                    ));
                }
                let path = raw_path.trim_end_matches('/');
                if path.is_empty() {
                    return Err(invalid(
                        "FORGE-16: repository URL has an empty repository path",
                    ));
                }
                let port_suffix = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
                let authority = format!("{}{port_suffix}", host.to_ascii_lowercase());
                if scheme == "ssh" {
                    canonical_ssh_binding(&authority, path)?
                } else {
                    format!("{scheme}://{authority}{path}")
                }
            }
            _ => {
                return Err(invalid(
                    "FORGE-16: unsupported repository endpoint URL scheme",
                ));
            }
        }
    } else if !raw.starts_with('/') && !raw.starts_with('.') && raw.contains(':') {
        if raw.trim() != raw {
            return Err(invalid(
                "FORGE-16: remote repository address must not have leading or trailing whitespace",
            ));
        }
        let Some((host, raw_path)) = raw.split_once(':') else {
            return Err(invalid("FORGE-16: invalid remote repository address"));
        };
        if host.is_empty()
            || host.contains('@')
            || host.contains('?')
            || host.contains('#')
            || host.chars().any(char::is_whitespace)
        {
            return Err(invalid(
                "FORGE-16: remote repository host must be non-empty without credentials or userinfo",
            ));
        }
        if raw_path.is_empty()
            || raw_path == "/"
            || raw_path.starts_with(':')
            || (!raw_path.starts_with('/') && raw_path.as_bytes().get(1) == Some(&b'~'))
            || raw_path.contains('?')
            || raw_path.contains('#')
            || raw_path.contains('\\')
            || raw_path.contains("//")
            || raw_path.split('/').any(|seg| seg == "." || seg == "..")
        {
            return Err(invalid(
                "FORGE-16: remote repository address has an empty or ambiguous path",
            ));
        }
        let path = raw_path.trim_end_matches('/');
        if path.is_empty() {
            return Err(invalid(
                "FORGE-16: remote repository address has an empty path",
            ));
        }
        canonical_ssh_binding(&host.to_ascii_lowercase(), path)?
    } else {
        // Plain local filesystem path: preserve significant leading/trailing whitespace verbatim
        // so the binding matches the exact directory Git opens.
        canonical_local_path(std::path::Path::new(raw))?
    };

    hgl_ai_bus::validate_fork_binding(&canonical).map_err(|_| {
        invalid("FORGE-16: repository endpoint failed canonical binding validation")
    })?;
    Ok(canonical)
}

/// Canonicalize an SSH repository path using Git's `connect.c` (`parse_connect_url`) tilde and
/// absolute-vs-relative path rules so `ssh://` URLs and scp-style addresses produce identical
/// bindings whenever Git invokes the same remote repository path.
fn canonical_ssh_binding(authority: &str, path: &str) -> Result<String> {
    let tilde_path = path
        .strip_prefix('/')
        .filter(|rest| rest.starts_with('~'))
        .or_else(|| path.starts_with('~').then_some(path));
    if let Some(tilde) = tilde_path {
        if let Some(home_rel) = tilde.strip_prefix("~/") {
            if home_rel.is_empty() {
                return Err(invalid(
                    "FORGE-16: remote SSH repository path must not be a bare tilde",
                ));
            }
            if home_rel.starts_with('~') {
                return Ok(format!("ssh-rel://{authority}/~/{home_rel}"));
            }
            return Ok(format!("ssh-rel://{authority}/{home_rel}"));
        }
        if !tilde.contains('/') {
            return Err(invalid(
                "FORGE-16: remote SSH repository path must include a repository after the tilde prefix",
            ));
        }
        return Ok(format!("ssh-rel://{authority}/{tilde}"));
    }
    if path.starts_with('/') {
        Ok(format!("ssh://{authority}{path}"))
    } else {
        Ok(format!("ssh-rel://{authority}/{path}"))
    }
}

fn has_raw_or_encoded_dot_segment(path: &str) -> bool {
    path.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        let decoded = lower.replace("%2e", ".");
        decoded == "." || decoded == ".."
    })
}

fn canonical_local_path(path: &std::path::Path) -> Result<String> {
    if !path.is_absolute() {
        return Err(invalid(
            "FORGE-16: local repository endpoint must be an absolute path",
        ));
    }
    let resolved = if path.exists() {
        std::fs::canonicalize(path)
            .map_err(|_| invalid("FORGE-16: could not canonicalize local repository path"))?
    } else {
        for comp in path.components() {
            if matches!(
                comp,
                std::path::Component::CurDir | std::path::Component::ParentDir
            ) {
                return Err(invalid(
                    "FORGE-16: non-existent local repository path must not contain '.' or '..'",
                ));
            }
        }
        path.to_path_buf()
    };
    let s = resolved
        .to_str()
        .ok_or_else(|| invalid("FORGE-16: local repository path must be valid UTF-8"))?;
    let trimmed = if s.len() > 1 {
        s.trim_end_matches('/')
    } else {
        s
    };
    Ok(format!("file:{trimmed}"))
}

/// Rewrite bare `#<n>` references inside a fork title to `<repo>!<n>` (FORGE-11) so only
/// the release commit's intake-backed `Fixes` lines carry public `#<n>` issue numbers.
fn neutralize_bare_issue_refs(repo: &str, title: &str) -> String {
    static BARE_REF: OnceLock<Regex> = OnceLock::new();
    let re = BARE_REF
        .get_or_init(|| Regex::new(r"(^|[^A-Za-z0-9_!])#([1-9][0-9]*)\b").expect("valid regex"));
    re.replace_all(title, format!("${{1}}{repo}!${{2}}"))
        .into_owned()
}

/// Generate a unique release attempt identifier (FORGE-9: no two attempts share a commit).
pub fn new_attempt_id(now: DateTime<Utc>) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut rand = [0u8; 8];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut rand))
        .is_err()
    {
        let mut h = Sha256::new();
        h.update(now.to_rfc3339_opts(SecondsFormat::Nanos, true).as_bytes());
        h.update(std::process::id().to_le_bytes());
        h.update(seq.to_le_bytes());
        let digest = h.finalize();
        rand.copy_from_slice(&digest[..8]);
    }
    format!(
        "{}-{}-{seq}",
        now.format("%Y%m%dT%H%M%SZ"),
        hex::encode(rand)
    )
}

#[tokio::test]
async fn prepare_binds_the_landed_version_until_public_confirmation() {
    struct HistoryReads {
        released: bool,
        reachable: bool,
    }
    impl TargetHistory for HistoryReads {
        async fn is_ancestor(&self, from: &str, to: &str) -> Result<bool> {
            Ok(match (from, to) {
                ("version", "previous") => self.released,
                ("version", "main") => self.reachable,
                ("previous", "version") => true,
                _ => panic!("unexpected ancestry query"),
            })
        }
        async fn tree_of(&self, commit: &str) -> Result<String> {
            assert_eq!(commit, "version");
            Ok("tree".into())
        }
    }
    let mut bump: store::BumpBinding = serde_json::from_value(serde_json::json!({
        "next":"1.2.3","tag":"v1.2.3","pr":7,"release_commit":"candidate"
    }))
    .unwrap();
    let pick = async |history: &HistoryReads, b: &store::BumpBinding| {
        choose_target_commit(history, "previous", "main", Some(b)).await
    };
    let mut history = HistoryReads {
        released: false,
        reachable: true,
    };
    assert!(pick(&history, &bump).await.is_err());
    bump.landed = Some("version".into());
    let (target, binding) = pick(&history, &bump).await.unwrap();
    assert_eq!(target, "version");
    assert_eq!(binding.unwrap().tree, "tree");
    bump.tree = Some("different".into());
    assert!(pick(&history, &bump).await.is_err());
    bump.tree = None;
    history.reachable = false;
    assert!(pick(&history, &bump).await.is_err());
    history.released = true;
    assert_eq!(pick(&history, &bump).await.unwrap(), ("main".into(), None));
    history.released = false;
    bump.superseded = true;
    assert_eq!(pick(&history, &bump).await.unwrap(), ("main".into(), None));
}
