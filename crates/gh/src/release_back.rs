//! Release-back: build the release commit `R`, changelog manifest, pin checks, and durable
//! record for `HGL_BUILD/release-back.<repo>` (FORGE-6, FORGE-8, FORGE-16, FORGE-17; #835).
//!
//! Slice 4a implements the pure Git, result-oriented forge port, and hub-state flow with
//! `--dry-run` (no push to the public repository). Slice 4b builds candidate checks,
//! promotion, and recovery on top of [`PreparedRelease`] and [`ReleaseBackRecord`].

pub mod git;
pub mod pins;
pub mod port;
pub mod store;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, SecondsFormat, Utc};
use hgl_ai_config::{CommitIdentity, Pin};
use hgl_ai_proto::repo_key;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Result, Settings, invalid, short};
use git::ReleaseWorkspace;
use pins::{CheckedPin, PinContext};
use port::{MergeCommitHint, ReleaseForgePort};
use store::ReleaseStore;

/// Maximum length of a sanitized manifest title (characters, PC-4).
pub const TITLE_MAX: usize = 200;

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
        Ok(())
    }
}

/// Durable record stored at `HGL_BUILD/release-back.<repo>` (§12.6, no age limit).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseBackRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<ConfirmedRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<ReleaseAttempt>,
}

impl ReleaseBackRecord {
    pub fn validate(&self) -> Result<()> {
        if let Some(c) = &self.confirmed {
            c.validate()?;
        }
        if let Some(a) = &self.attempt {
            a.validate()?;
        }
        Ok(())
    }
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
    crate::bump::check_repo(opts.repo)?;
    opts.identity
        .validate("forge.release.identity")
        .map_err(invalid)?;
    let repo = repo_key(opts.repo);

    let ws = ReleaseWorkspace::new().await?;
    let public_ep = public_port.git_endpoint(&repo)?;
    let fork_ep = fork_port.git_endpoint(&repo)?;
    if normalize_endpoint_url(&fork_ep.url) == normalize_endpoint_url(&public_ep.url) {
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

    let existing_record = store.load_record(&repo).await?.map(|(r, _)| r);
    let (base_release, base_fork_commit) =
        resolve_base(&ws, &public_main, &fork_main, existing_record.as_ref()).await?;

    let bump = store.load_bump(&repo).await?;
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
            return Err(invalid(format!(
                "nothing to release for {repo}: fork commit {} is already released",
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
    Ok(PreparedRelease {
        plan,
        workspace: ws,
    })
}

/// Resolve `(P, M-prev)` from public `main`'s `Fork-Commit` trailer and `HGL_BUILD/release-back.<repo>` (FORGE-16).
async fn resolve_base(
    ws: &ReleaseWorkspace,
    public_main: &str,
    fork_main: &str,
    record: Option<&ReleaseBackRecord>,
) -> Result<(String, String)> {
    let trailers = ws.fork_commit_trailers(public_main).await?;
    let trailer_m = match trailers.as_slice() {
        [] => None,
        [only] => {
            hgl_ai_proto::check_head(only).map_err(|_| {
                invalid(format!(
                    "FORGE-16: invalid Fork-Commit trailer on public main {}",
                    short(public_main)
                ))
            })?;
            Some(only.clone())
        }
        _ => {
            return Err(invalid(format!(
                "FORGE-16: public main {} carries multiple Fork-Commit trailers",
                short(public_main)
            )));
        }
    };

    if let Some(confirmed) = record.and_then(|r| r.confirmed.as_ref()) {
        if confirmed.release_commit != public_main {
            return Err(invalid(format!(
                "FORGE-16: public main ({}) disagrees with recorded last confirmed release ({})",
                short(public_main),
                short(&confirmed.release_commit)
            )));
        }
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
                Ok((public_main.to_string(), from_trailer.clone()))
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
                Ok((public_main.to_string(), public_main.to_string()))
            }
        }
    } else {
        match trailer_m {
            Some(from_trailer) => Ok((public_main.to_string(), from_trailer)),
            None => {
                if !ws.is_ancestor(public_main, fork_main).await? {
                    return Err(invalid(format!(
                        "FORGE-16: public main ({}) has no Fork-Commit trailer and is not contained in fork main ({})",
                        short(public_main),
                        short(fork_main)
                    )));
                }
                Ok((public_main.to_string(), public_main.to_string()))
            }
        }
    }
}

/// Choose target fork commit `M`: bound unreleased version commit if present (FORGE-17), else fork `main`.
async fn choose_target_commit(
    ws: &ReleaseWorkspace,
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

fn normalize_endpoint_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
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
