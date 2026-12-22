//! The forge port (docs/design.md §12, FORGE-2).
//!
//! Defines one typed, functional interface for what the gate and the lander ask of a forge:
//! pull requests and refs, changed files and diffs, tier and owner-question evidence, review
//! threads, checks, comments, branch updates, and exact-head landing writes.
//!
//! Callers depend only on [`Forge`] and its domain types; adapters own REST/GraphQL
//! transport, pagination, headers, and URL construction. No GitHub-only notions (node IDs,
//! GraphQL cursors, transport flags) cross this boundary.

pub mod backlog;
pub mod bump;
pub mod closing;
pub mod forgejo;
pub mod git;
pub mod github;
pub mod http;
pub mod intake;
mod private_text;
mod pull_times;
pub mod release_back;
pub mod tree_state;
pub mod types;
pub mod version_only;
pub mod write;

pub use types::{
    Asked, Checks, Comment, FAILED, FileList, Merge, RateLimit, Review, Stop, Submission,
    hold_active, label_tier, landing_read_error, parse_land_pull, parse_time, same_account,
};
pub use write::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, CreatedIssue, Fence, ForgeWrite, Gitlink,
    GitlinkCommit, NewIssue, NewPullRequest, OpenedPullRequest, PostedComment, PublishedBranch,
    Rerun, ReviewSubmission, ReviewVerdict, ThreadReply, ThreadResolution,
};

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;

use crate::exec::Gh;
use crate::guard::Guard;
use crate::{Error, Result, Settings};
use types::issue_comment_batch;

/// Supported forge providers behind the functional [`Forge`] port (FORGE-2).
pub use hgl_ai_config::ForgeProvider;

/// A repository's resolved working-forge profile (`#847` contract).
///
/// Carries only non-secret repository metadata (`profile_id`, `provider`, `owner`, `web_base`,
/// `api_base`, `clone_url`, `legacy_github`). Private role credentials travel separately in
/// [`RoleCredential`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRepo {
    pub repo: String,
    pub profile_id: String,
    pub provider: ForgeProvider,
    pub owner: String,
    /// Empty disables public links on named profiles (`#847` invariant).
    pub web_base: String,
    pub api_base: String,
    pub clone_url: String,
    pub legacy_github: bool,
}

impl ResolvedRepo {
    /// Compare the protected API repository and the actual Git push route
    /// across service and doctor configurations without publishing URLs.
    pub fn landing_route(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for field in [&self.api_base, &self.owner, &self.repo, &self.clone_url] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        hex::encode(hash.finalize())
    }

    /// Construct a normalized resolved repository profile.
    pub fn new(
        repo: impl Into<String>,
        provider: ForgeProvider,
        owner: impl Into<String>,
        web_base: impl Into<String>,
        api_base: impl Into<String>,
        clone_url: impl Into<String>,
    ) -> Self {
        Self {
            repo: repo.into(),
            profile_id: String::new(),
            provider,
            owner: owner.into(),
            web_base: web_base.into().trim_end_matches('/').to_owned(),
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            clone_url: clone_url.into(),
            legacy_github: false,
        }
    }

    /// Convert a resolved repository from `hgl_ai_config::Config::resolve_forge_repos()`,
    /// applying legacy GitHub defaults when `legacy_github == true` (`#847` invariants) and
    /// preserving empty `web_base` (disabled public links) on named profiles.
    pub fn from_config(cfg: hgl_ai_config::ResolvedRepo) -> Self {
        if cfg.legacy_github {
            let mut derived = github::legacy_resolved_repo(&cfg.owner, &cfg.repo, &cfg.clone_url);
            derived.profile_id = cfg.profile_id;
            derived.legacy_github = true;
            if !cfg.web_base.is_empty() {
                derived.web_base = cfg.web_base.trim_end_matches('/').to_owned();
            }
            if !cfg.api_base.is_empty() {
                derived.api_base = cfg.api_base.trim_end_matches('/').to_owned();
            }
            return derived;
        }
        Self {
            repo: cfg.repo,
            profile_id: cfg.profile_id,
            provider: cfg.provider,
            owner: cfg.owner,
            web_base: cfg.web_base.trim_end_matches('/').to_owned(),
            api_base: cfg.api_base.trim_end_matches('/').to_owned(),
            clone_url: cfg.clone_url,
            legacy_github: false,
        }
    }

    /// Derive a legacy GitHub working-repo profile from `[github]` owner/clone_url.
    pub fn from_legacy_github(owner: &str, repo: &str, clone_url: &str) -> Self {
        github::legacy_resolved_repo(owner, repo, clone_url)
    }

    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    pub fn is_default_github_api(&self) -> bool {
        github::is_default_api_base(&self.api_base)
    }
}

/// Private, role-scoped credential references supplied separately from public repo metadata.
///
/// Paths are redacted from `Debug` output and never placed in public projections.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RoleCredential {
    pub role: Option<String>,
    pub token_file: Option<PathBuf>,
    pub landing_token_file: Option<PathBuf>,
}

impl fmt::Debug for RoleCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoleCredential")
            .field("role", &self.role)
            .field(
                "token_file",
                &self.token_file.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "landing_token_file",
                &self.landing_token_file.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// The pull request fields the gate and lander read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PullRequest {
    pub number: u64,
    pub state: String,
    pub merged: bool,
    /// Upper-case mergeability state (`CLEAN`, `UNSTABLE`, `DIRTY`, `BLOCKED`, `BEHIND`, `UNKNOWN`, ...).
    pub mergeable_state: String,
    /// `None` while the forge has not computed mergeability yet.
    pub mergeable: Option<bool>,
    pub head: String,
    pub branch: String,
    pub head_repo: Option<String>,
    pub base: String,
    pub draft: bool,
    /// The title as given: a provider that marks a draft in it leaves the mark out.
    pub title: String,
    pub body: String,
    pub merge_commit: Option<String>,
    pub url: String,
    pub review_tier: Option<u8>,
    pub held: bool,
    pub merged_at: Option<DateTime<Utc>>,
}

impl PullRequest {
    pub fn head_is_on(&self, full_repo: &str) -> bool {
        self.head_repo
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(full_repo))
    }
}

/// The latest run of one check or commit status at a commit (by name; a re-run has a higher id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub commit_status: bool,
}

impl CheckRun {
    /// Completed with a conclusion that does not hold a merge back.
    pub fn passed(&self) -> bool {
        self.status == "completed"
            && matches!(
                self.conclusion.as_deref(),
                Some("success" | "neutral" | "skipped")
            )
    }

    pub fn failed(&self) -> bool {
        matches!(
            self.conclusion.as_deref(),
            Some("failure" | "error" | "cancelled" | "timed_out")
        )
    }

    pub fn is_commit_status(&self) -> bool {
        self.commit_status
    }
}

/// One changed file of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFile {
    pub name: String,
    pub status: String,
}

/// One changed file path and status in a commit comparison (no line counts required).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedPath {
    pub path: String,
    pub previous_path: Option<String>,
    pub status: String,
}

/// One changed file's unified patch with its line counts, as evidence a reader quotes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePatch {
    pub path: String,
    pub previous_path: Option<String>,
    /// Its hunks, from the first `@@` line; `None` when the forge shows none (a binary
    /// file, or a rename or mode change alone).
    pub patch: Option<String>,
    pub additions: u64,
    pub deletions: u64,
}

/// One changed file with line counts for review-tier classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFileStat {
    pub path: String,
    pub previous_path: Option<String>,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
}

impl DiffFileStat {
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.path.as_str()).chain(self.previous_path.as_deref())
    }
}

/// Line counts of one changed file for review-tier classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineCountBound {
    /// Exact Git default `diff --numstat` counts.
    Exact { additions: u64, deletions: u64 },
    /// Exact counts could not be established, with a proven lower bound on
    /// `additions + deletions` (`0` when no lower bound is known).
    AtLeast(u64),
}

impl LineCountBound {
    /// Exact `additions + deletions` when known.
    pub fn exact_changes(self) -> Option<u64> {
        match self {
            Self::Exact {
                additions,
                deletions,
            } => Some(additions.saturating_add(deletions)),
            Self::AtLeast(_) => None,
        }
    }

    /// Proven lower bound on `additions + deletions`.
    pub fn min_changes(self) -> u64 {
        match self {
            Self::Exact {
                additions,
                deletions,
            } => additions.saturating_add(deletions),
            Self::AtLeast(min) => min,
        }
    }
}

/// One changed file of a pull request for review-tier classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierDiffFile {
    pub path: String,
    pub previous_path: Option<String>,
    pub status: String,
    pub counts: LineCountBound,
}

impl TierDiffFile {
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.path.as_str()).chain(self.previous_path.as_deref())
    }
}

impl From<DiffFileStat> for TierDiffFile {
    fn from(file: DiffFileStat) -> Self {
        Self {
            path: file.path,
            previous_path: file.previous_path,
            status: file.status,
            counts: LineCountBound::Exact {
                additions: file.additions,
                deletions: file.deletions,
            },
        }
    }
}

/// Complete changed files of a pull request for review-tier classification, with exact
/// per-file counts or proven lower bounds where exact default counts are unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierDiff {
    pub files: Vec<TierDiffFile>,
    /// Exact total `additions + deletions` across all `files` in Git's default diff when
    /// known (e.g. from Forgejo's pull request totals when no `.gitattributes` `diff`
    /// attribute applies).
    pub total_changes: Option<u64>,
}

impl TierDiff {
    pub fn from_exact(files: Vec<DiffFileStat>) -> Self {
        let total = files.iter().fold(0u64, |sum, f| {
            sum.saturating_add(f.additions).saturating_add(f.deletions)
        });
        Self {
            files: files.into_iter().map(TierDiffFile::from).collect(),
            total_changes: Some(total),
        }
    }
}

/// Commit metadata returned by a bounded commit read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitMeta {
    pub sha: String,
    pub tree: Option<String>,
    pub parents: Vec<String>,
}

/// A file's content at one commit, as [`Forge::file_at`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoFile {
    /// The blob's object id: equal ids are equal content.
    pub blob: String,
    pub content: Vec<u8>,
}

/// One inline review comment on a pull request's code, as the forge gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineComment {
    pub author: String,
    /// When it was made, as the forge gives it (RFC 3339).
    pub created_at: Option<String>,
    /// A reply in a conversation, not its opening comment.
    pub reply: bool,
    /// The commit the comment was made on.
    pub commit: Option<String>,
    pub path: Option<String>,
    /// The line in `commit`'s version of `path`; `None` for a comment on a removed line.
    pub line: Option<u64>,
}

/// An open pull request's number and current head commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPrHead {
    pub number: u64,
    pub head: String,
}

/// An issue identified by its repository (`owner/repo`, lower case) and number.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IssueRef {
    pub full_repo: String,
    pub number: u64,
}

impl IssueRef {
    pub fn new(full_repo: impl Into<String>, number: u64) -> Self {
        Self {
            full_repo: full_repo.into().to_ascii_lowercase(),
            number,
        }
    }
}

/// Issue metadata read for review-tier classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierIssue {
    pub full_repo: String,
    pub number: u64,
    pub labels: Vec<String>,
    pub is_pull_request: bool,
}

/// Whether a label history event added or removed a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelAction {
    Added,
    Removed,
}

/// One label history entry on an issue or pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelHistoryEntry {
    pub id: u64,
    pub action: LabelAction,
    pub label: String,
    pub actor: Option<String>,
    pub at: DateTime<Utc>,
}

/// Pull request snapshot carrying all fields needed for review-tier and auto-land checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierPullSnapshot {
    pub head_sha: String,
    pub head_branch: String,
    pub head_repo: Option<String>,
    pub base_sha: String,
    pub base_branch: String,
    pub base_repo: String,
    pub changed_files: usize,
    pub labels: Vec<String>,
    pub author: Option<String>,
    pub number: Option<u64>,
    pub open: Option<bool>,
    pub draft: Option<bool>,
    /// Full landing pull request when the snapshot carries all landing-gate fields.
    pub landing_pr: Option<PullRequest>,
}

/// One review thread on a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewThread {
    /// Opaque provider thread identifier (GraphQL thread ID on GitHub; starter comment ID on Forgejo).
    pub id: String,
    pub resolved: bool,
    pub first_comment: Option<ReviewThreadComment>,
    /// Opaque provider version. Forgejo binds comment content (excluding
    /// its own replies) and the observed publication. A resolve takes it back
    /// ([`ForgeWrite::resolve_review_thread_as_read`]) so it closes no comment read after it.
    /// `None` where the forge keeps resolution itself.
    pub seen: Option<String>,
}

/// The opening comment of a review thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewThreadComment {
    pub author: Option<String>,
    pub author_is_bot: bool,
    pub body: String,
    pub commit: Option<String>,
    /// Safe link to this discussion comment constructed by the adapter, if available.
    pub discussion_url: Option<String>,
}

/// One review of a pull request, as the review record counts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewEvent {
    pub author: String,
    pub commit: Option<String>,
    /// When it was submitted, as the forge gives it (RFC 3339).
    pub submitted_at: Option<String>,
}

/// A pull request's conversation and reviews, for its review record (`landed.log`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewActivity {
    pub comments: Vec<Comment>,
    /// Empty unless asked for.
    pub reviews: Vec<ReviewEvent>,
}

/// Validated exact-head target for landing writes (approval, dismissal, merge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingTarget {
    pub repo: String,
    pub full: String,
    pub owner: String,
    pub number: u64,
    pub head: String,
}

impl LandingTarget {
    /// Construct a validated target from `owner/repo`, pull request number, and exact 40-hex head.
    pub fn from_full(full: &str, number: u64, head: &str) -> Result<Self> {
        let (owner, repo) = full
            .split_once('/')
            .ok_or_else(|| crate::invalid("invalid pull request merge target"))?;
        let valid = [owner, repo]
            .iter()
            .all(|s| hgl_ai_proto::build::check_repo(s).is_ok());
        if !valid || number == 0 || hgl_ai_proto::check_head(head).is_err() {
            return Err(crate::invalid("invalid pull request merge target"));
        }
        Ok(Self {
            repo: repo.to_owned(),
            full: full.to_owned(),
            owner: owner.to_owned(),
            number,
            head: head.to_owned(),
        })
    }

    /// Construct a validated target for `repo` under `settings.owner`.
    pub fn new(settings: &Settings, repo: &str, number: u64, head: &str) -> Result<Self> {
        Self::from_full(&settings.full(repo), number, head)
    }
}

/// Bounded pull request snapshot read right before an exact-head landing write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingPullSnapshot {
    pub number: u64,
    pub held: bool,
    pub open: bool,
    pub draft: bool,
    pub base: String,
    pub head: String,
}

/// Decisive state of a pull request review relevant to landing approval or sign-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Dismissed,
    Other,
}

/// The decision a dismissal affected. Forgejo reports the current flag
/// separately and does not publish a corresponding restoration event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewDismissal {
    pub decision: ReviewState,
    /// First possible interruption of the decision, if it can be dated.
    pub first_at: Option<i64>,
}

/// One pull request review returned by the forge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullReview {
    pub id: u64,
    /// Evidence of publication of the decisive review, in RFC 3339 format.
    pub published_at: Option<String>,
    /// Last known update of the visible decision. Never dates an earlier transition.
    pub updated_at: Option<i64>,
    pub author: String,
    /// Live state, including any subsequent restoration.
    pub state: ReviewState,
    pub dismissal: Option<ReviewDismissal>,
    pub commit: Option<String>,
    pub body: String,
}

impl PullReview {
    pub fn publication_second(&self) -> Option<i64> {
        DateTime::parse_from_rfc3339(self.published_at.as_deref()?)
            .ok()
            .map(|at| at.timestamp())
    }

    fn original_decision(&self) -> ReviewState {
        self.dismissal.map_or(self.state, |d| d.decision)
    }

    /// A later restoration cannot date the end of a historical dismissal.
    /// Only a cutoff strictly before the first possible interruption proves continuity.
    pub fn decision_at(&self, cutoff: i64) -> ReviewState {
        match self.dismissal {
            None => self.state,
            Some(d) if d.first_at.is_some_and(|at| at > cutoff) => d.decision,
            Some(_) => ReviewState::Dismissed,
        }
    }
}

/// The PR read after both hosts confirmed the staged merge.
pub enum LandingCheckpoint {
    /// The forge acknowledged the exact merge at the original head.
    Marked(Box<PullRequest>),
    /// The original ask ended without acknowledgement. A base change
    /// closes the ask while leaving the retargeted PR untouched.
    Closed { retargeted: bool },
    /// The PR acquired a new head that needs its own review.
    HeadMoved(String),
}

/// Record a post-push result before the provider drops the staged ref.
pub trait LandingJournal: Sync {
    /// Original base and merge, only for the ask that dispatched this push.
    fn recovery_stage(&self) -> Option<(&str, &str)>;

    /// Durable proof the worker stopped before pushing or Git rejected
    /// this exact attempt. The main histories must still be checked.
    fn submission_excluded(&self) -> bool;

    /// Retain the exact primary push before attempting replication.
    fn primary_confirmed<'a>(
        &'a self,
        target: &'a LandingTarget,
        merge: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    /// Bind a prior direct push to the service ask after verifying its
    /// parents and primary history, before any mirror repair or forge mark.
    fn adopt<'a>(
        &'a self,
        target: &'a LandingTarget,
        base: &'a str,
        merge: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn record<'a>(
        &'a self,
        target: &'a LandingTarget,
        merge: &'a str,
        outcome: &'a LandingCheckpoint,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

/// Domain checks invoked by [`Forge::merge_at_head`] before submitting the merge write.
///
/// Providers run any provider-specific preparation (such as GitHub's landing gate approval)
/// before `check_stack`, reconfirm `(pr, main)` under `guard`, run `check_automatic`, and
/// roll back provider-specific preparation if a check refuses or the head moved (PC-1).
pub trait LandingChecks: Sync {
    /// Check whether `target` is blocked by an unlanded stacked predecessor.
    /// Returning `Ok(Some(why))` refuses the merge and cleans up any provider preparation.
    fn check_stack(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }

    /// Check whether an automatic (coordinator) landing is still eligible after target
    /// confirmation. Returning `Ok(Some(why))` refuses the merge.
    fn check_automatic(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }

    /// The unresolved review findings on `target` at its head, read from the forge right
    /// before the merge (FORGE-5): `Ok(Some(why))` while one blocks, which refuses the merge.
    /// An incomplete read is an error. A provider whose merge is one request, judged by the
    /// gate's read just before, need not call it.
    fn check_findings(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }

    /// Refresh the review requirement and receipts before the final
    /// confirmation of a target whose head the write itself cannot fence.
    fn check_review(&self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// If authorized by tree, check even a reused stage before any write.
    fn expected_tree(&self) -> Option<&str> {
        None
    }

    /// Persist the start of a potentially successful submission. Call after
    /// preflight, immediately before the merge request or push to main.
    /// Supply the staged commit when pushing an already constructed merge.
    /// An error here must prevent that write.
    fn before_dispatch(&self, _staged: Option<&str>) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Only for a pre-submission stop or a definite primary rejection.
    /// A transport failure or missing status must leave submission pending.
    fn push_stopped(&self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Task issues the pull request is declared to close (from `--closes`, PR/task
    /// ledgers, registered trees, or configured branch prefix), in addition to any
    /// `Closes-task:` field in the pull request body.
    fn declared_closing_issues(&self) -> impl Future<Output = Result<Vec<IssueRef>>> + Send {
        async { Ok(Vec::new()) }
    }
}

/// No-op [`LandingChecks`] for direct exact-head merges without extra domain checks.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoLandingChecks;

impl LandingChecks for NoLandingChecks {}

/// Opaque provider-owned post-merge cleanup handle returned by [`Forge::merge_at_head`].
///
/// Callers pass this handle back to [`Forge::finish_landing`] once the merge outcome is
/// settled; providers without post-merge cleanup leave it empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LandingAttempt(pub(crate) Option<String>);

/// One poll result for an in-flight asynchronous merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergePoll {
    Done(Merge),
    InProgress {
        status: String,
    },
    /// A transient unreadable/5xx poll reply that may be retried until the deadline.
    Retryable {
        detail: String,
    },
}

/// How a pull request's head commit was made, for recognising the train's own merges.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeadCommit {
    pub sha: String,
    /// The first line of the commit message.
    pub headline: Option<String>,
    /// The forge account the commit's author email maps to.
    pub author: Option<String>,
    /// The signature verified.
    pub signature_valid: Option<bool>,
    /// The forge itself signed it (a merge made through the forge's API).
    pub signed_by_forge: Option<bool>,
    pub parent_count: Option<u64>,
    pub first_parent: Option<String>,
}

/// The conversation comments read on a pull request, oldest first, each once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Conversation {
    pub read: Vec<Comment>,
    /// Set when the provider could not read a run of comments between its windows.
    pub gap: Option<ConversationGap>,
}

/// The comments after an unread run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConversationGap {
    pub after: Vec<Comment>,
    /// The earliest `created_at` after the unread run, if any comment follows it.
    pub resume_at: Option<String>,
}

/// The checks at a pull request's head, summarised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckSummary {
    pub state: Checks,
    /// Checks passed and in all, when the forge counts them.
    pub counts: Option<(u64, u64)>,
}

/// One open pull request with the evidence a round or the train judges it on (FORGE-2, 2b).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenPullEvidence {
    /// Forge login of the PR author, when known.
    pub author: Option<String>,
    pub number: u64,
    pub draft: bool,
    pub head: String,
    pub branch: String,
    pub cross_repository: bool,
    pub base: String,
    pub url: String,
    pub labels: Vec<String>,
    /// False when the provider could not list every label.
    pub labels_complete: bool,
    pub unresolved_threads: u64,
    pub conversation: Conversation,
    pub reviews: Vec<Review>,
    /// The head commit, when the forge returned the commit at `head`.
    pub head_commit: Option<HeadCommit>,
    /// `None` when the head has no checks at all.
    pub checks: Option<CheckSummary>,
    /// The diff's added and deleted lines at `head`, when the forge says (PC-1: counted
    /// again whenever the head moves).
    pub lines: Option<(u64, u64)>,
}

/// One repository's open pull requests as a round read them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoRound {
    pub repo: String,
    /// The `main` commit as the forge reported it (unvalidated).
    pub main: Option<String>,
    /// The pull requests read; `None` when the forge returned no list.
    pub pulls: Option<Vec<OpenPullEvidence>>,
    /// How many pull requests the forge listed, readable or not.
    pub listed: usize,
    /// Every open pull request is in `pulls`.
    pub complete: bool,
    /// The forge has more open pull requests than `pulls`; with neither this nor
    /// `complete`, the forge did not say.
    pub more: bool,
    /// How many open pull requests the forge counts, when it says.
    pub total: Option<u64>,
}

/// One coordinator round's read of every configured repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round {
    /// In the order of the configured repositories; absent for those with no answer.
    pub repos: Vec<RepoRound>,
    /// Configured repositories the forge gave no answer for.
    pub missing: Vec<String>,
    /// The read allowance the provider reports after the round; a provider without one
    /// reports [`RateLimit::unmetered`].
    pub allowance: RateLimit,
}

impl Round {
    pub fn repo(&self, repo: &str) -> Option<&RepoRound> {
        self.repos.iter().find(|r| r.repo == repo)
    }
}

/// An issue or pull request as an issue read reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueSummary {
    pub number: u64,
    pub title: Option<String>,
    /// `open` or `closed`.
    pub state: String,
    pub is_pull_request: bool,
    pub labels: Vec<String>,
    /// The body as the forge holds it now (an edit after filing replaces it).
    pub body: Option<String>,
    /// The author's login.
    pub author: Option<String>,
    /// When the issue was filed, as the forge reports it.
    pub created_at: Option<String>,
}

/// A comment with the forge's stable id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentRecord {
    pub id: u64,
    pub comment: Comment,
}

/// Which pull requests of a branch to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchPulls {
    Open,
    Merged,
    /// Open or closed, merged or not.
    Any,
}

/// A pull request found by its head branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchPull {
    pub number: u64,
    pub head: String,
    pub branch: String,
    pub head_repo: Option<String>,
    /// The base branch, when the forge reported it.
    pub base: Option<String>,
    pub body: String,
}

/// A merged pull request holding a commit, with its final head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPull {
    pub number: u64,
    pub head: String,
}

/// An open pull request as a listing reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPull {
    /// Forge login of the PR author, when known.
    pub author: Option<String>,
    pub number: u64,
    pub head: String,
    pub branch: String,
    pub head_repo: Option<String>,
    pub draft: bool,
}

/// Where a pull request's branch lives: what a task lookup needs, without the merge
/// fields a gate decides on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullSource {
    pub number: u64,
    /// `open` or `closed`.
    pub state: String,
    pub branch: String,
    pub head: String,
    /// `owner/repo` of the head branch; `None` when the forge does not report it.
    pub head_repo: Option<String>,
}

/// A pull request's times and size: what its timeline needs, without the merge fields a
/// gate decides on (a forge behind a GitHub-shaped API does not send them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullTimes {
    pub number: u64,
    pub head: String,
    pub branch: String,
    pub created_at: Option<DateTime<Utc>>,
    /// `None` unless it merged.
    pub merged_at: Option<DateTime<Utc>>,
    /// Added plus deleted lines, when the forge reports both.
    pub changed_lines: Option<u64>,
    /// The description, empty when it has none.
    pub body: String,
}

/// A pull request with who opened it and where it merges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullIdentity {
    pub pr: PullRequest,
    pub author: Option<String>,
    /// The description, empty when it has none.
    pub body: String,
    /// `owner/repo` of the base branch.
    pub base_repo: Option<String>,
}

/// A pull request as `land check` reads it (hgl-ai#1761): the fields both a GitHub-shaped API
/// and Forgejo send, none of GitHub's merge-state fields. Mergeability is Git's answer, not
/// the forge's.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LandPull {
    pub number: u64,
    /// `open` or `closed`.
    pub state: String,
    pub merged: bool,
    pub draft: bool,
    /// The branch it merges into.
    pub base: String,
    /// The full head commit.
    pub head: String,
    /// The head branch.
    pub branch: String,
    /// `owner/repo` of the head branch; `None` when the forge does not say.
    pub head_repo: Option<String>,
    /// Who opened it; `None` when the forge does not say.
    pub author: Option<String>,
    /// Its label names, complete.
    pub labels: Vec<String>,
}

/// A controller hold follows the PR across pushes until explicitly cleared.
pub const LANDING_HOLD: &str = "pull request has the hold label";

pub fn is_landing_hold(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("hold")
}

/// The fleet-wide reads of the coordinator, the backlog and intake (FORGE-2, 2b). A provider
/// owns its batching, paging and allowance; each answer is complete or an error.
pub trait FleetReads: Sync {
    /// Every configured repository's open pull requests, with each `main` head.
    fn open_pull_requests(&self) -> impl Future<Output = Result<Round>> + Send;

    /// The issues of every configured repository by work label, at `now`.
    fn backlog(&self, now: DateTime<Utc>) -> impl Future<Output = Result<backlog::Reading>> + Send;

    /// The issues and pull requests changed since `from`.
    fn changed_since(
        &self,
        from: DateTime<Utc>,
    ) -> impl Future<Output = Result<intake::Reading>> + Send;

    /// The fleet's credential can read the forge; `Error::Auth` with the fix otherwise.
    fn check_access(&self) -> impl Future<Output = Result<()>> + Send;

    /// When a refused read may resume, if the provider knows.
    fn read_resume_at(&self) -> impl Future<Output = Option<DateTime<Utc>>> + Send;
}

/// The fleet's readers, one per provider serving some of its repositories (FORGE-2,
/// FORGE-12): each provider reads its own subset its own way, and the answers are put back
/// in the configured order of the repositories.
pub struct Fleet<'a, G> {
    /// The configured repositories, in order.
    order: Vec<String>,
    /// `github.queue_priority`, applied to the merged queue.
    queue_priority: Vec<String>,
    /// The GitHub-served repositories, read in one batch; `None` when there are none.
    github: Option<github::GithubFleet<'a, G>>,
    /// The Forgejo-served repositories, each through its own profile; `None` when there are
    /// none. Boxed, as is each of its futures: every fleet read's future, and the
    /// coordinator's, would otherwise pass the workspace's future-size threshold.
    forgejo: Option<Box<forgejo::ForgejoFleet>>,
}

/// Construct the fleet's readers, partitioning the repositories by their provider.
pub fn for_fleet<'a, G: Gh>(gh: &'a G, settings: &'a Settings) -> Result<Fleet<'a, G>> {
    let mut github_repos = Vec::new();
    let mut forgejo_repos = Vec::new();
    let mut foreign = Vec::new();
    let mut principal: Option<RoleCredential> = None;
    for repo in &settings.repos {
        let resolved = settings.resolved_repo(repo);
        let credential = settings.role_credential_for(repo);
        match resolved.provider {
            // GitHub's batch serves one owner on one API under one principal.
            ForgeProvider::Github
                if resolved.owner.eq_ignore_ascii_case(&settings.owner)
                    && resolved.is_default_github_api()
                    && principal.as_ref().is_none_or(|p| *p == credential) =>
            {
                principal = Some(credential);
                github_repos.push(repo.clone())
            }
            ForgeProvider::Github => foreign.push(repo.clone()),
            ForgeProvider::Forgejo => forgejo_repos.push((repo.clone(), resolved, credential)),
        }
    }
    if !foreign.is_empty() {
        return Err(Error::Unsupported(format!(
            "fleet reads across GitHub owners, APIs or credentials ({})",
            foreign.join(", ")
        )));
    }
    let github = match principal {
        Some(credential) => {
            let mut subset = settings.clone();
            subset.repos = github_repos;
            Some(github::GithubFleet::new(gh, subset, &credential)?)
        }
        None => None,
    };
    let forgejo = if forgejo_repos.is_empty() {
        None
    } else {
        let repos = forgejo_repos
            .into_iter()
            .map(|(repo, resolved, credential)| Ok((repo, forgejo_provider(resolved, credential)?)))
            .collect::<Result<Vec<_>>>()?;
        Some(Box::new(forgejo::ForgejoFleet::new(
            settings.clone(),
            repos,
        )))
    };
    Ok(Fleet {
        order: settings.repos.clone(),
        queue_priority: settings.queue_priority.clone(),
        github,
        forgejo,
    })
}

#[cfg(any(test, feature = "test-util"))]
impl<'a, G> Fleet<'a, G> {
    /// A fleet over given readers (tests).
    pub fn from_parts(
        settings: &Settings,
        github: Option<github::GithubFleet<'a, G>>,
        forgejo: Option<forgejo::ForgejoFleet>,
    ) -> Self {
        Self {
            order: settings.repos.clone(),
            queue_priority: settings.queue_priority.clone(),
            github,
            forgejo: forgejo.map(Box::new),
        }
    }
}

impl<G> Fleet<'_, G> {
    fn index(&self, repo: &str) -> usize {
        self.order
            .iter()
            .position(|r| r == repo)
            .unwrap_or(self.order.len())
    }
}

/// The allowance of a fleet reading from its providers' (FORGE-2): the first metered one
/// (only GitHub meters reads today), else unmetered. The one rule for the round, the
/// backlog and intake.
pub(crate) fn fleet_allowance<'r>(rates: impl IntoIterator<Item = &'r RateLimit>) -> RateLimit {
    let unmetered = RateLimit::unmetered();
    rates
        .into_iter()
        .find(|r| **r != unmetered)
        .cloned()
        .unwrap_or(unmetered)
}

/// Providers' rounds as one, in the configured order, with [`fleet_allowance`].
pub fn merge_rounds(order: &[String], parts: Vec<Round>) -> Round {
    let index = |repo: &str| order.iter().position(|r| r == repo).unwrap_or(order.len());
    let allowance = fleet_allowance(parts.iter().map(|p| &p.allowance));
    let mut repos = Vec::new();
    let mut missing = Vec::new();
    for part in parts {
        repos.extend(part.repos);
        missing.extend(part.missing);
    }
    repos.sort_by_key(|r| index(&r.repo));
    missing.sort_by_key(|r| index(r));
    Round {
        repos,
        missing,
        allowance,
    }
}

/// Providers' backlogs as one, read at `now` (one `# read` stamp): counts, labels and the
/// screening and unassigned sets joined; one queue rebuilt through
/// [`crate::backlog::order`] then `queue_priority`, so the bytes are those of a single read
/// of the same issues; samples and missing repositories in the configured order; and
/// [`fleet_allowance`]. With no configured repository answering it is an error (an empty
/// queue would say nothing is claimable): the rule is the fleet's, not a provider's.
pub fn merge_backlogs(
    order: &[String],
    queue_priority: &[String],
    now: DateTime<Utc>,
    parts: Vec<backlog::Reading>,
) -> Result<backlog::Reading> {
    use backlog::{Backlog, Candidate, Reading};
    let index = |repo: &str| order.iter().position(|r| r == repo);
    let last = |repo: &str| index(repo).unwrap_or(order.len());
    let rate = fleet_allowance(parts.iter().map(|p| &p.rate));
    let mut b = Backlog {
        read: hgl_ai_proto::utc_stamp(now),
        ..Backlog::default()
    };
    let mut queue: Vec<Candidate> = Vec::new();
    let mut samples = Vec::new();
    let mut missing = Vec::new();
    for part in parts {
        let p = part.backlog;
        b.open.extend(p.open);
        b.labels.extend(p.labels);
        b.screenable.extend(p.screenable);
        b.unassigned.extend(p.unassigned);
        for q in p.queue {
            let i = index(&q.repo)
                .ok_or_else(|| crate::invalid("a backlog row of an unconfigured repository"))?;
            let created = hgl_ai_proto::parse_stamp(&q.created)
                .ok_or_else(|| crate::invalid("a backlog row without its creation time"))?;
            queue.push((i, q.number, q.priority, created, q.title));
        }
        samples.extend(part.samples);
        missing.extend(part.missing);
    }
    if !order.is_empty() && missing.len() >= order.len() {
        return Err(Error::Response {
            what: "backlog".into(),
            msg: "no repository answered".into(),
        });
    }
    b.queue = backlog::order(queue, order);
    backlog::prioritise(&mut b, queue_priority);
    samples.sort_by_key(|s| last(&s.repo));
    missing.sort_by_key(|r| last(r));
    Ok(Reading {
        backlog: b,
        samples,
        rate,
        missing,
    })
}

impl<G: Gh> FleetReads for Fleet<'_, G> {
    async fn open_pull_requests(&self) -> Result<Round> {
        let mut parts = Vec::new();
        if let Some(github) = &self.github {
            parts.push(github.open_pull_requests().await?);
        }
        if let Some(forgejo) = &self.forgejo {
            parts.push(Box::pin(forgejo.open_pull_requests()).await?);
        }
        Ok(merge_rounds(&self.order, parts))
    }

    async fn backlog(&self, now: DateTime<Utc>) -> Result<backlog::Reading> {
        let mut parts = Vec::new();
        if let Some(github) = &self.github {
            parts.push(github.backlog(now).await?);
        }
        if let Some(forgejo) = &self.forgejo {
            parts.push(Box::pin(forgejo.backlog(now)).await?);
        }
        if parts.is_empty() {
            return Err(Error::Unsupported("backlog of no repository".into()));
        }
        merge_backlogs(&self.order, &self.queue_priority, now, parts)
    }

    /// Every provider's changes as one: an error if any provider's read fails, and no
    /// complete scan (`items: None`) if any provider's scan paused, never one provider's
    /// half (the coordinator advances its watermark only on a complete scan).
    async fn changed_since(&self, from: DateTime<Utc>) -> Result<intake::Reading> {
        let parts = [
            match &self.github {
                Some(github) => Some(github.changed_since(from).await?),
                None => None,
            },
            match &self.forgejo {
                Some(forgejo) => Some(Box::pin(forgejo.changed_since(from)).await?),
                None => None,
            },
        ];
        let parts: Vec<_> = parts.into_iter().flatten().collect();
        let rate = fleet_allowance(parts.iter().map(|p| &p.rate));
        let mut items = Some(Vec::new());
        for part in parts {
            match (items.as_mut(), part.items) {
                (Some(all), Some(more)) => all.extend(more),
                _ => items = None,
            }
        }
        // In the configured order of the repositories, then by number.
        if let Some(items) = items.as_mut() {
            items.sort_by_key(|item| (self.index(&item.repo), item.node.number));
        }
        Ok(intake::Reading { rate, items })
    }

    /// Every provider's credential must read its forge; the first refusal is returned.
    async fn check_access(&self) -> Result<()> {
        if let Some(github) = &self.github {
            github.check_access().await?;
        }
        if let Some(forgejo) = &self.forgejo {
            Box::pin(forgejo.check_access()).await?;
        }
        Ok(())
    }

    /// The latest time any provider reports (only a metered one has a reset).
    async fn read_resume_at(&self) -> Option<DateTime<Utc>> {
        let github = match &self.github {
            Some(github) => github.read_resume_at().await,
            None => None,
        };
        let forgejo = match &self.forgejo {
            Some(forgejo) => forgejo.read_resume_at().await,
            None => None,
        };
        github.max(forgejo)
    }
}

/// The most [`Forge::config_main_head`]'s GitHub reference read may read.
pub const CONFIG_MAIN_MAX: usize = 16 << 10;
/// The most [`Forge::config_commit_parents`] may read.
pub const CONFIG_COMMIT_MAX: usize = hgl_ai_bus::MAX_VALUE_BYTES;

/// Functional forge port for the merge gate and the lander (FORGE-2).
pub trait Forge: Sync {
    /// Optional token for authenticated read-only Git fetches (receipt carry, build trees).
    fn git_read_token(&self) -> Option<&str> {
        None
    }

    /// Web URL of a commit on this forge.
    fn commit_url(&self, repo: &str, head: &str) -> String;

    /// Web URL of a check run or commit status on this forge.
    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String;

    /// Web URL of a pull request's files view on this forge.
    fn pr_files_url(&self, repo: &str, number: u64) -> String;

    /// Read a pull request and verify it matches `number`.
    fn fetch_pr(&self, repo: &str, number: u64)
    -> impl Future<Output = Result<PullRequest>> + Send;

    /// Pull request `number`'s state, branch, head and source repository. A provider whose
    /// `pulls/N` lacks the merge fields [`Self::fetch_pr`] requires reads only these.
    fn pull_source(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<PullSource>> + Send {
        async move {
            let pr = self.fetch_pr(repo, number).await?;
            Ok(PullSource {
                number: pr.number,
                state: pr.state,
                branch: pr.branch,
                head: pr.head,
                head_repo: pr.head_repo,
            })
        }
    }

    /// Pull request `number`'s times and changed lines.
    fn pull_times(&self, repo: &str, number: u64)
    -> impl Future<Output = Result<PullTimes>> + Send;

    /// Current commit SHA of `main`.
    fn main_head(&self, repo: &str) -> impl Future<Output = Result<String>> + Send;

    /// Current commit SHA of `main`, or `Ok(None)` when the repository has no `main` branch.
    fn main_head_if_present(
        &self,
        repo: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send;

    /// Bounded read of `main` used right before landing writes and dispatch.
    fn landing_main_head(&self, repo: &str) -> impl Future<Output = Result<String>> + Send;

    /// Parent commit SHAs of `sha`.
    fn commit_parents(
        &self,
        repo: &str,
        sha: &str,
    ) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// Bounded read of a commit's metadata (`sha`, `tree`, `parents`), or `Ok(None)` if absent.
    fn commit_meta(
        &self,
        repo: &str,
        sha: &str,
    ) -> impl Future<Output = Result<Option<CommitMeta>>> + Send;

    /// How many commits `base` has that `head` does not.
    fn commits_behind(
        &self,
        repo: &str,
        head: &str,
        base: &str,
    ) -> impl Future<Output = Result<u64>> + Send;

    /// Commit `(sha, message)` pairs in `base..head` when needed for landing checks.
    /// Providers that rely on legacy stubs without commit-message data return `Ok(None)`.
    fn landing_commit_messages(
        &self,
        _repo: &str,
        _base: &str,
        _head: &str,
    ) -> impl Future<Output = Result<Option<Vec<(String, String)>>>> + Send {
        async { Ok(None) }
    }

    /// Complete sorted unique list of changed file paths between `base` and `head`.
    /// Returns [`Error::IncompleteComparison`] if completeness cannot be established.
    fn compare_files(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// Complete list of changed file paths (with statuses and rename sources) between `base` and `head`.
    /// Returns [`Error::IncompleteComparison`] if completeness cannot be established.
    fn compare_changes(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> impl Future<Output = Result<Vec<ChangedPath>>> + Send;

    /// Complete changed files with line counts of pull request `number` at exact `head`
    /// against `base` (for review-tier classification).
    ///
    /// Providers own completeness verification (e.g. GitHub enforces its 300-file comparison
    /// limit against the PR's changed-file count; Forgejo uses PR file stats on matching
    /// merge bases or bounded blob diffs / [`Error::IncompleteComparison`]).
    fn pull_diff_stats(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> impl Future<Output = Result<Vec<DiffFileStat>>> + Send;

    /// Complete changed files of pull request `number` at exact `head` against `base` for
    /// review-tier classification, carrying exact line counts or proven lower bounds where
    /// exact per-file Git default counts cannot be established.
    fn pull_tier_diff(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> impl Future<Output = Result<TierDiff>> + Send {
        async move {
            Ok(TierDiff::from_exact(
                self.pull_diff_stats(repo, number, base, head).await?,
            ))
        }
    }

    /// Every changed file of pull request `number` at exactly `head` against `base` (their
    /// three-dot comparison) with its patch, for evidence a reader quotes (the judgement
    /// pre-check). Complete, or [`Error::IncompleteComparison`].
    fn pull_patches(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> impl Future<Output = Result<Vec<FilePatch>>> + Send;

    /// Changed files of pull request `number`.
    fn pr_files(&self, repo: &str, number: u64)
    -> impl Future<Output = Result<Vec<PrFile>>> + Send;

    /// Unified diff of pull request `number`.
    fn pr_diff(&self, repo: &str, number: u64) -> impl Future<Output = Result<String>> + Send;

    /// Open pull requests in `repo` with their numbers and current head SHAs.
    fn open_pr_heads(&self, repo: &str) -> impl Future<Output = Result<Vec<OpenPrHead>>> + Send;

    /// All commits reachable from `head` and absent from `base`.
    fn unlanded_commits(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> impl Future<Output = Result<BTreeSet<String>>> + Send;

    /// Whether `ancestor` is an ancestor of (or identical to) `descendant`.
    fn is_ancestor(
        &self,
        repo: &str,
        ancestor: &str,
        descendant: &str,
    ) -> impl Future<Output = Result<bool>> + Send;

    /// All review threads on pull request `number`.
    fn review_threads(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<Vec<ReviewThread>>> + Send;

    /// All check runs and commit statuses at `head`.
    fn commit_checks(
        &self,
        repo: &str,
        head: &str,
    ) -> impl Future<Output = Result<Vec<CheckRun>>> + Send;

    /// Issues referenced as closed by pull request `number` (for tier classification).
    fn closing_issues(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<Vec<IssueRef>>> + Send;

    /// Issues referenced as closed by pull request `number`, failing closed if completeness
    /// cannot be verified (for the owner-question gate).
    fn verified_closing_issues(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<Vec<IssueRef>>> + Send;

    /// Complete label names of `issue`, or `Ok(None)` when the issue does not exist.
    fn issue_labels(
        &self,
        issue: &IssueRef,
    ) -> impl Future<Output = Result<Option<Vec<String>>>> + Send;

    /// Issue details for tier classification, or `Ok(None)` when the issue does not exist.
    fn tier_issue(
        &self,
        issue: &IssueRef,
    ) -> impl Future<Output = Result<Option<TierIssue>>> + Send;

    /// Label addition/removal history for `label` on `issue`.
    fn label_history(
        &self,
        issue: &IssueRef,
        label: &str,
    ) -> impl Future<Output = Result<Vec<LabelHistoryEntry>>> + Send;

    /// Pull request snapshot carrying all tier-evidence fields.
    fn tier_pull(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<TierPullSnapshot>> + Send;

    /// Whether a release-bump pull request changes only its configured version sources.
    fn is_version_only_bump(
        &self,
        repo: &str,
        base: &str,
        head: &str,
        branch: &str,
    ) -> impl Future<Output = Result<bool>> + Send;

    /// Whether `number` in `repo` is a closed issue (and not a pull request).
    fn is_closed_issue(&self, repo: &str, number: u64)
    -> impl Future<Output = Result<bool>> + Send;

    /// Comments on issue or pull request `number`.
    fn issue_comments(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<Vec<Comment>>> + Send;

    /// Every comment on pull request `number`, and every review of it when `reviews`, for its
    /// review record: complete, or an error.
    fn review_activity(
        &self,
        repo: &str,
        number: u64,
        reviews: bool,
    ) -> impl Future<Output = Result<ReviewActivity>> + Send;

    /// Post a comment on issue or pull request `number`. What an error leaves is as for
    /// [`ForgeWrite::post_comment_unless_declined`].
    fn post_comment(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Ask the forge to merge the base branch into pull request `number` at `expected_head`.
    fn update_branch(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// The repository owner's genuine decisive reviews on `target`, newest first.
    ///
    /// Providers filter out any provider-internal landing-gate approval reviews so callers
    /// observe only genuine owner sign-offs and `ChangesRequested` blocks.
    /// Historical replay requests publication times. Live approval does not need them.
    fn owner_reviews(
        &self,
        target: &LandingTarget,
        with_publication_times: bool,
    ) -> impl Future<Output = Result<Vec<PullReview>>> + Send;

    fn latest_owner_review(
        &self,
        target: &LandingTarget,
    ) -> impl Future<Output = Result<Option<PullReview>>> + Send {
        async { Ok(self.owner_reviews(target, false).await?.into_iter().next()) }
    }

    /// Bounded snapshot of `target`'s pull request right before a landing write.
    fn landing_pull(
        &self,
        target: &LandingTarget,
    ) -> impl Future<Output = Result<LandingPullSnapshot>> + Send;

    /// Whether the forge is ready to accept a landing merge of `pr` at exact `(main, head)`
    /// before writing the landing intent.
    ///
    /// `GithubForge` checks its speculative test merge commit (`pr.merge_commit`) against
    /// `(main, head)`; `ForgejoForge` checks `pr.mergeable == Some(true)` against live `main`.
    fn landing_merge_ready(
        &self,
        repo: &str,
        pr: &PullRequest,
        main: &str,
        head: &str,
    ) -> impl Future<Output = Result<bool>> + Send;

    /// Merge `target` at its exact head against `main`, running `checks` before submitting.
    ///
    /// Providers own all branch-protection and merge transport mechanics (GitHub checks owner
    /// review, posts/reuses its gate approval, runs `checks`, confirms `(pr, main)` under
    /// `guard`, dismisses stale approvals on head move/refusal, and submits `merge-async`;
    /// Forgejo checks owner review, runs `checks`, confirms `(pr, main)` under `guard`, and
    /// performs a synchronous exact-head merge).
    fn merge_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> impl Future<Output = Result<(Submission, LandingAttempt)>> + Send;

    /// Complete provider-side landing cleanup once the merge outcome is settled (e.g.
    /// dismissing a stale gate approval on GitHub if `result` is not `Merge::Merged` and the
    /// head moved). Default implementation is a no-op for providers with no post-merge cleanup.
    fn finish_landing(
        &self,
        _target: &LandingTarget,
        _guard: Guard<'_>,
        _attempt: LandingAttempt,
        _result: &Merge,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Poll an accepted asynchronous merge request.
    fn poll_merge(
        &self,
        repo: &str,
        number: u64,
        request_id: &str,
    ) -> impl Future<Output = Result<MergePoll>> + Send;

    /// Finish the landing of `target` that an earlier attempt of this lander began and left
    /// after `main` moved (PC-10): `Ok(true)` when the forge now shows it merged at
    /// `target.head`, `Ok(false)` when nothing of it is pending and the landing goes on as
    /// usual. Asked only while the caller's landing record holds an intent at that head; a
    /// provider whose merge is one request has nothing to finish.
    fn resume_landing(
        &self,
        _target: &LandingTarget,
        _guard: Guard<'_>,
    ) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    // Slice 2b (#830): the train, routing, batch and bridge reads.

    /// Every open pull request of `repo` with its Ready evidence (no review threads, reviews
    /// or checks), complete.
    fn open_pull_evidence(
        &self,
        repo: &str,
    ) -> impl Future<Output = Result<Vec<OpenPullEvidence>>> + Send;

    /// The commit `sha`, or `Ok(None)` when the forge has no such commit.
    fn head_commit(
        &self,
        repo: &str,
        sha: &str,
    ) -> impl Future<Output = Result<Option<HeadCommit>>> + Send;

    /// Issue or pull request `number`, or `Ok(None)` when it does not exist.
    fn issue(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<Option<IssueSummary>>> + Send;

    /// The pull requests whose head is `branch` of this repository, complete.
    fn branch_pulls(
        &self,
        repo: &str,
        branch: &str,
        which: BranchPulls,
    ) -> impl Future<Output = Result<Vec<BranchPull>>> + Send;

    /// Every open pull request of `repo`, complete.
    fn open_pulls(&self, repo: &str) -> impl Future<Output = Result<Vec<OpenPull>>> + Send;

    /// The merged pull requests of `repo` holding commit `sha` (a full commit id), complete
    /// (hgl-ai#1224). GitHub: those it associates with the commit. Forgejo keeps no such
    /// association: those whose final head is `sha`.
    fn merged_pulls_holding(
        &self,
        repo: &str,
        sha: &str,
    ) -> impl Future<Output = Result<Vec<MergedPull>>> + Send;

    /// Every conversation comment on issue or pull request `number` with its id, complete.
    fn comment_records(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<Vec<CommentRecord>>> + Send;

    /// Pull request `number` with its author and base repository.
    fn pull_identity(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<PullIdentity>> + Send;

    /// Pull request `number` as `land check` reads it ([`LandPull`]). A provider without
    /// this read refuses.
    fn land_pull(
        &self,
        _repo: &str,
        _number: u64,
    ) -> impl Future<Output = Result<LandPull>> + Send {
        async {
            Err(Error::Invalid(
                "this forge has no land check pull request read".into(),
            ))
        }
    }

    // Slice 2d (#920): the pin reads.

    /// The commit the submodule at `path` pins at `rev` (a commit or a branch) of `repo`, or
    /// `Ok(None)` when no pin is read there: `path` absent, another kind of entry, or a
    /// submodule entry without a full commit id (no evidence).
    fn gitlink(
        &self,
        repo: &str,
        path: &str,
        rev: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send;

    // #926: the landed repository configuration and the shadow pre-check's reads.

    /// `main`'s commit for activating landed configuration: GitHub's reference read bounded
    /// at [`CONFIG_MAIN_MAX`]; Forgejo's branch reply carries the head commit's message, so
    /// it keeps the landing read's bound.
    fn config_main_head(&self, repo: &str) -> impl Future<Output = Result<String>> + Send;

    /// Parent commit SHAs of `sha`, from a read bounded at [`CONFIG_COMMIT_MAX`] on every
    /// provider.
    fn config_commit_parents(
        &self,
        repo: &str,
        sha: &str,
    ) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// The path of every file in the tree of commit `rev` of `repo`, from a complete listing.
    fn paths_at(
        &self,
        _repo: &str,
        _rev: &str,
    ) -> impl Future<Output = Result<Vec<String>>> + Send {
        async { Err(Error::Unsupported("paths_at".into())) }
    }

    /// The file at `path` in commit `rev` of `repo`, or `Ok(None)` when `path` is absent
    /// there. Bounded to a configuration file; another kind of entry is an error.
    fn file_at(
        &self,
        repo: &str,
        path: &str,
        rev: &str,
    ) -> impl Future<Output = Result<Option<RepoFile>>> + Send;

    /// Whether `tip` has a commit `merge` lacks: `main` has moved past a landed merge.
    /// `false` when `tip` is `merge` or behind it.
    fn moved_past(
        &self,
        repo: &str,
        merge: &str,
        tip: &str,
    ) -> impl Future<Output = Result<bool>> + Send;

    /// Every inline review comment on pull request `number`, read whole.
    fn inline_comments(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = Result<Vec<InlineComment>>> + Send;
}

/// The configured forge adapter for a repository (FORGE-2).
///
/// The `G` executor parameter is scoped to the `Github` variant (`GhCli` by default) so
/// non-GitHub providers (`Forgejo`) can be constructed without any [`Gh`] executor.
pub enum Adapter<'a, G = crate::exec::GhCli> {
    Github(github::GithubForge<'a, G>),
    Forgejo(forgejo::ForgejoForge<'a>),
}

/// Construct a forge adapter from a resolved working repository and private role credential
/// (`#847` contract, FORGE-2). `gh` is required only for the `github` provider.
pub fn for_resolved<'a, G: Gh>(
    gh: Option<&'a G>,
    resolved: ResolvedRepo,
    credential: RoleCredential,
) -> Result<Adapter<'a, G>> {
    match resolved.provider {
        ForgeProvider::Github => {
            let gh = gh.ok_or_else(|| crate::invalid("github provider requires a Gh executor"))?;
            Ok(Adapter::Github(github::GithubForge::from_resolved(
                gh, resolved, credential,
            )?))
        }
        ForgeProvider::Forgejo => Ok(Adapter::Forgejo(forgejo_provider(resolved, credential)?)),
    }
}

/// The Forgejo provider of a resolved repository; in tests, over the scripted transport in
/// [`test_transport::CURRENT`] while it is set.
fn forgejo_provider(
    resolved: ResolvedRepo,
    credential: RoleCredential,
) -> Result<forgejo::ForgejoForge<'static>> {
    #[cfg(any(test, feature = "test-util"))]
    if let Ok(scripted) = test_transport::CURRENT.try_with(std::sync::Arc::clone) {
        return forgejo::ForgejoForge::with_transport(scripted, resolved, credential);
    }
    forgejo::ForgejoForge::from_resolved(resolved, credential)
}

/// Tests: a Forgejo repository resolved from settings ([`for_repo`]) is served over the
/// scripted transport in [`test_transport::CURRENT`] while it is set, so a caller's whole
/// path to its provider runs without a network.
#[cfg(any(test, feature = "test-util"))]
pub mod test_transport {
    tokio::task_local! {
        pub static CURRENT: std::sync::Arc<dyn super::http::Transport>;
    }
}

/// Web URL of issue `number` of `repo` on the forge that serves it.
pub fn issue_url(settings: &Settings, repo: &str, number: u64) -> String {
    let resolved = settings.resolved_repo(repo);
    match resolved.provider {
        ForgeProvider::Github => github::issue_url(&resolved, number),
        ForgeProvider::Forgejo => format!(
            "{}/{}/issues/{number}",
            resolved.web_base,
            resolved.full_name()
        ),
    }
}

/// Web URL of pull request `number` of `repo` on the forge that serves it.
pub fn pr_url(settings: &Settings, repo: &str, number: u64) -> String {
    let resolved = settings.resolved_repo(repo);
    match resolved.provider {
        ForgeProvider::Github => github::pr_url(&resolved, number),
        ForgeProvider::Forgejo => format!(
            "{}/{}/pulls/{number}",
            resolved.web_base,
            resolved.full_name()
        ),
    }
}

/// Web URL of pull request `number`'s changed files on the forge that serves `repo`.
pub fn pr_files_url(settings: &Settings, repo: &str, number: u64) -> String {
    format!("{}/files", pr_url(settings, repo, number))
}

/// Construct a non-GitHub forge adapter from a resolved working repository and private role
/// credential without requiring a [`Gh`] CLI executor (`FORGE-19`).
pub fn for_resolved_http(
    resolved: ResolvedRepo,
    credential: RoleCredential,
) -> Result<Adapter<'static, crate::exec::GhCli>> {
    for_resolved::<crate::exec::GhCli>(None, resolved, credential)
}

/// The read token of `repo`'s credential, as its API reads use it (hgl-ai#1220).
pub fn read_token(settings: &Settings, repo: &str) -> Result<String> {
    let file = settings
        .role_credential_for(repo)
        .token_file
        .ok_or_else(|| Error::Auth("no read credential for this repository".into()))?;
    github::read_role_token(&file)
}

/// The HTTP `Authorization` value of a Git read of `repo` on a forge other than GitHub:
/// its profile's own token (hgl-ai#1220), never the GitHub token and never through `gh`.
pub fn git_read_header(settings: &Settings, repo: &str) -> Result<String> {
    use base64::Engine as _;
    let token = read_token(settings, repo)?;
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
    Ok(format!("Basic {basic}"))
}

/// The credential of a repository's Git read (hgl-ai#1220).
#[derive(Debug, PartialEq, Eq)]
pub enum FetchAuth {
    /// GitHub, through `gh`'s credential helper, with this token if any.
    Github(Option<String>),
    /// Another forge: this `Authorization` header, never through `gh`.
    Header(String),
}

impl FetchAuth {
    pub fn git_read(&self) -> git::GitRead<'_> {
        match self {
            FetchAuth::Github(token) => git::GitRead::Github(token.as_deref()),
            FetchAuth::Header(header) => git::GitRead::Header(header),
        }
    }
}

/// The same credential as the repository's API read: another forge's profile token, never
/// GitHub's; a GitHub repository's own profile token when it has one, else `fleet` (the
/// token `gh` runs with). A token that cannot be read is refused for this repository only.
pub fn fetch_auth(fleet: Option<&str>, settings: &Settings, repo: &str) -> Result<FetchAuth> {
    let unreadable = |_| Error::Invalid("the repository's profile token cannot be read".into());
    if !settings.github_serves(repo) {
        return git_read_header(settings, repo)
            .map(FetchAuth::Header)
            .map_err(unreadable);
    }
    if settings.has_own_credential(repo) {
        return read_token(settings, repo)
            .map(|token| FetchAuth::Github(Some(token)))
            .map_err(unreadable);
    }
    Ok(FetchAuth::Github(fleet.map(str::to_owned)))
}

/// Adapter factory for operations spanning more than one configured repository.
pub fn by_repo<'a, G: Gh>(
    gh: &'a G,
    settings: &'a Settings,
    bus: &'a Bus,
) -> impl Fn(&str) -> Result<Adapter<'a, G>> {
    move |repo| Ok(for_repo(gh, settings, repo)?.with_hub(Some(bus)))
}

/// Resolve `repo` from [`Settings`] and construct its configured forge adapter.
pub fn for_repo<'a, G: Gh>(
    gh: &'a G,
    settings: &'a Settings,
    repo: &str,
) -> Result<Adapter<'a, G>> {
    // Explicit gate and land requests must not reach the legacy fallback for the tap.
    settings.ensure_not_tap(repo)?;
    let adapter = for_resolved(
        Some(gh),
        settings.resolved_repo(repo),
        settings.role_credential_for(repo),
    )?
    .with_landing_mirror(settings.landing_mirror(repo))
    .with_landing_alert(AlertRoute::new(settings, repo))
    .with_branch_prefix(&settings.branch_prefix);
    Ok(match adapter {
        Adapter::Github(f) => Adapter::Github(f.with_reserve(settings.hold_below)),
        forgejo @ Adapter::Forgejo(_) => forgejo,
    })
}

impl<'a, G> Adapter<'a, G> {
    /// Cover both the initial push and completion of an earlier staged landing.
    pub fn with_landing_journal(mut self, journal: &'a dyn LandingJournal) -> Self {
        if let Self::Forgejo(f) = &mut self {
            f.landing_journal = Some(journal);
        }
        self
    }

    /// Give the provider the hub for its own records (FORGE-5's finding records). A
    /// provider that keeps none ignores it; no caller reads them.
    pub fn with_hub(self, hub: Option<&'a Bus>) -> Self {
        match (self, hub) {
            (Self::Forgejo(f), Some(hub)) => Self::Forgejo(f.with_findings(hub)),
            (adapter, _) => adapter,
        }
    }

    /// Read through the hub without opening records as a side effect of inspection.
    pub fn with_existing_findings(self, hub: &'a Bus) -> Self {
        match self {
            Self::Forgejo(f) => Self::Forgejo(f.with_existing_findings(hub)),
            other => other,
        }
    }

    /// Give the provider the second host its landings are staged on (FORGE-15). A provider
    /// whose forge keeps its own copy ignores it.
    pub fn with_landing_mirror(self, mirror: Option<&str>) -> Self {
        match (self, mirror) {
            (Self::Forgejo(f), Some(m)) => Self::Forgejo(f.with_landing_mirror(m)),
            (adapter, _) => adapter,
        }
    }

    /// Give the provider where it alerts when the second host fails a landing (FORGE-15).
    pub fn with_landing_alert(self, route: AlertRoute) -> Self {
        match self {
            Self::Forgejo(f) => Self::Forgejo(f.with_landing_alert(route)),
            adapter => adapter,
        }
    }

    /// Configure the task branch prefix used for branch-based task declarations.
    pub fn with_branch_prefix(self, prefix: &str) -> Self {
        match self {
            Self::Github(f) => Self::Github(f.with_branch_prefix(prefix)),
            Self::Forgejo(f) => Self::Forgejo(f.with_branch_prefix(prefix)),
        }
    }
}

/// Read and post issue comments for durable report reconciliation.
pub trait IssueComments: Sync {
    fn comment_writer(&self) -> impl Future<Output = Result<String>> + Send;

    fn issue_comment_batch(
        &self,
        repo: &str,
        number: u64,
        since: DateTime<Utc>,
        observed_at: DateTime<Utc>,
        position: Option<CommentPosition>,
        read: CommentRead,
    ) -> impl Future<Output = Result<IssueCommentBatch>> + Send;

    fn post_issue_comment(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> impl Future<Output = Result<CommentOutcome>> + Send;
}

impl<G: Gh> IssueComments for Adapter<'_, G> {
    /// The authenticated account that ordinary issue comments use on this adapter.
    async fn comment_writer(&self) -> Result<String> {
        let user = match self {
            Self::Github(f) => f.comment_user().await?,
            Self::Forgejo(f) => f.comment_user().await?,
        };
        user["login"]
            .as_str()
            .filter(|login| {
                !login.is_empty() && login.len() <= 100 && !login.chars().any(char::is_control)
            })
            .map(str::to_owned)
            .ok_or_else(|| crate::invalid("forge did not identify the comment writer"))
    }

    /// One bounded read in the outstanding write's reconciliation range.
    async fn issue_comment_batch(
        &self,
        repo: &str,
        number: u64,
        since: DateTime<Utc>,
        observed_at: DateTime<Utc>,
        position: Option<CommentPosition>,
        read: CommentRead,
    ) -> Result<IssueCommentBatch> {
        match self {
            Self::Github(f) => {
                f.comment_page_since(repo, number, since, position, read)
                    .await
            }
            Self::Forgejo(f) => {
                let from = match position {
                    Some(CommentPosition::Since(from)) => from.max(since),
                    _ => since,
                };
                f.comment_window(repo, number, from, observed_at).await
            }
        }
    }
    async fn post_issue_comment(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<CommentOutcome> {
        self.post_comment_unless_declined(repo, number, body).await
    }
}

const COMMENT_SCAN_PAGE_SIZE: usize = 20;

#[derive(Clone, Copy)]
pub enum CommentRead {
    Reconcile,
    VerifyResend,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, PartialEq, Eq, serde::Serialize)]
pub enum CommentPosition {
    Since(DateTime<Utc>),
    Offset {
        page: std::num::NonZeroU32,
        after_id: u64,
        #[serde(default)]
        min_count: u64,
    },
}

pub enum CommentProgress {
    More(CommentPosition),
    End,
    Incomplete,
}

pub struct IssueCommentBatch {
    pub comments: Vec<Comment>,
    pub progress: CommentProgress,
}

/// The credential a Git push of `repo`'s branch to `url` is made with: the repository
/// provider's answer ([`ForgeWrite::push_credential`]), so the push, the API writes and
/// [`ForgeWrite::writer_login`] are one principal. A local path (a rehearsal or fixture
/// repository) has no forge principal: the executor's, which must permit a Git write.
pub fn push_credential<G: Gh>(
    gh: &G,
    settings: &Settings,
    repo: &str,
    url: &str,
) -> Result<Option<String>> {
    if url.starts_with('/') && !url.contains("..") {
        return Ok(gh.git_write_token()?.map(str::to_owned));
    }
    Ok(for_repo(gh, settings, repo)?
        .push_credential(repo, url)?
        .map(str::to_owned))
}

/// The URL path a contents read ([`Forge::gitlink`], [`Forge::file_at`]) asks for `path` at
/// `rev`: every segment of `path` percent-encoded (a configured pin path such as `deps/c++` is
/// any Git path), refusing an empty, `.` or `..` segment (so nothing leaves the contents read),
/// a control character or an over-long path; and `rev` a commit id or a branch name of
/// `[A-Za-z0-9._/-]`, so it needs no escaping in the query.
pub(crate) fn contents_query(path: &str, rev: &str) -> Result<String> {
    if path.len() > 512 || path.chars().any(char::is_control) {
        return Err(crate::invalid("invalid repository path"));
    }
    let mut encoded = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(crate::invalid("invalid repository path"));
        }
        let mut out = String::with_capacity(segment.len());
        for b in segment.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        encoded.push(out);
    }
    let plain = rev
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
    if !plain || hgl_ai_proto::check_branch(rev).is_err() {
        return Err(crate::invalid("invalid repository revision"));
    }
    Ok(format!("contents/{}?ref={rev}", encoded.join("/")))
}

/// Send `text` to the alert recipient as a note retained under `id`, unless `id` was sent before.
/// Best-effort: bus errors are logged and never mask the refusal.
async fn send_alert_once(
    bus: &Bus,
    controller: &hgl_ai_proto::Seat,
    id: &str,
    text: String,
    repo_key: &str,
    number: u64,
    head: &str,
) {
    match bus.retained_note(Some(controller), 1, id).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("checking retained alert: {e}");
            return;
        }
    }
    let mut note = hgl_ai_proto::Note::new(
        controller.clone(),
        controller.clone(),
        hgl_ai_proto::Kind::Note,
        text,
    );
    note.repo = Some(repo_key.to_owned());
    note.issue = number;
    note.head = Some(head.to_owned());
    if let Err(e) = bus.send_with_id(&note, id).await {
        tracing::warn!("sending alert: {e}");
    }
}

/// Where a landing's alert about the second host goes: the controller, and the repository
/// as the hub names it (FORGE-15).
#[derive(Clone, Debug)]
pub struct AlertRoute {
    controller: hgl_ai_proto::Seat,
    runtime: String,
    repo: String,
}

impl AlertRoute {
    pub fn new(s: &Settings, repo: &str) -> Self {
        Self {
            controller: s.controller.clone(),
            runtime: s.controller_runtime.clone(),
            repo: s.repo_name(repo),
        }
    }

    /// The alert's id and text: one for each repository, pull request and head, whichever
    /// step failed. `step` is a fixed phrase naming the step, never a URL or Git's output.
    pub fn second_host(
        &self,
        number: u64,
        head: &str,
        step: &str,
        moved: Option<bool>,
    ) -> (String, String) {
        let id = format!(
            "forge-second-host/{}/{number}/{}",
            self.repo,
            head.to_ascii_lowercase()
        );
        let main = match moved {
            Some(true) => "the forge's main moved to the landing",
            Some(false) => "the forge's main did not move",
            // A resumed landing: the staged merge could not be read to compare with it.
            None => "whether the forge's main moved is not known",
        };
        let text = format!(
            "[{}] Alert: the second host failed for {}#{number} at {}: {step}; {main}; nothing is acknowledged.",
            self.runtime,
            self.repo,
            crate::short(head),
        );
        (id, text)
    }
}

/// Emit one deduplicated controller alert when the second host did not take a landing
/// (FORGE-15), for each repository, pull request and head.
pub(crate) async fn alert_second_host_once(
    route: &AlertRoute,
    bus: &Bus,
    number: u64,
    head: &str,
    step: &str,
    moved: Option<bool>,
) {
    let (id, text) = route.second_host(number, head, step, moved);
    send_alert_once(bus, &route.controller, &id, text, &route.repo, number, head).await;
}

impl<G: Gh> Forge for Adapter<'_, G> {
    fn git_read_token(&self) -> Option<&str> {
        match self {
            Self::Github(f) => f.git_read_token(),
            Self::Forgejo(f) => f.git_read_token(),
        }
    }

    fn commit_url(&self, repo: &str, head: &str) -> String {
        match self {
            Self::Github(f) => f.commit_url(repo, head),
            Self::Forgejo(f) => f.commit_url(repo, head),
        }
    }

    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String {
        match self {
            Self::Github(f) => f.check_url(repo, head, check),
            Self::Forgejo(f) => f.check_url(repo, head, check),
        }
    }

    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        match self {
            Self::Github(f) => f.pr_files_url(repo, number),
            Self::Forgejo(f) => f.pr_files_url(repo, number),
        }
    }

    async fn fetch_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        match self {
            Self::Github(f) => f.fetch_pr(repo, number).await,
            Self::Forgejo(f) => f.fetch_pr(repo, number).await,
        }
    }

    async fn pull_source(&self, repo: &str, number: u64) -> Result<PullSource> {
        match self {
            Self::Github(f) => f.pull_source(repo, number).await,
            Self::Forgejo(f) => f.pull_source(repo, number).await,
        }
    }

    async fn land_pull(&self, repo: &str, number: u64) -> Result<LandPull> {
        match self {
            Self::Github(f) => f.land_pull(repo, number).await,
            Self::Forgejo(f) => f.land_pull(repo, number).await,
        }
    }

    async fn pull_times(&self, repo: &str, number: u64) -> Result<PullTimes> {
        match self {
            Self::Github(f) => f.pull_times(repo, number).await,
            Self::Forgejo(f) => f.pull_times(repo, number).await,
        }
    }

    async fn main_head(&self, repo: &str) -> Result<String> {
        match self {
            Self::Github(f) => f.main_head(repo).await,
            Self::Forgejo(f) => f.main_head(repo).await,
        }
    }

    async fn main_head_if_present(&self, repo: &str) -> Result<Option<String>> {
        match self {
            Self::Github(f) => f.main_head_if_present(repo).await,
            Self::Forgejo(f) => f.main_head_if_present(repo).await,
        }
    }

    async fn landing_main_head(&self, repo: &str) -> Result<String> {
        match self {
            Self::Github(f) => f.landing_main_head(repo).await,
            Self::Forgejo(f) => f.landing_main_head(repo).await,
        }
    }

    async fn commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        match self {
            Self::Github(f) => f.commit_parents(repo, sha).await,
            Self::Forgejo(f) => f.commit_parents(repo, sha).await,
        }
    }

    async fn commit_meta(&self, repo: &str, sha: &str) -> Result<Option<CommitMeta>> {
        match self {
            Self::Github(f) => f.commit_meta(repo, sha).await,
            Self::Forgejo(f) => f.commit_meta(repo, sha).await,
        }
    }

    async fn commits_behind(&self, repo: &str, head: &str, base: &str) -> Result<u64> {
        match self {
            Self::Github(f) => f.commits_behind(repo, head, base).await,
            Self::Forgejo(f) => f.commits_behind(repo, head, base).await,
        }
    }

    async fn landing_commit_messages(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        match self {
            Self::Github(f) => f.landing_commit_messages(repo, base, head).await,
            Self::Forgejo(f) => f.landing_commit_messages(repo, base, head).await,
        }
    }

    async fn compare_files(&self, repo: &str, base: &str, head: &str) -> Result<Vec<String>> {
        match self {
            Self::Github(f) => f.compare_files(repo, base, head).await,
            Self::Forgejo(f) => f.compare_files(repo, base, head).await,
        }
    }

    async fn compare_changes(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>> {
        match self {
            Self::Github(f) => f.compare_changes(repo, base, head).await,
            Self::Forgejo(f) => f.compare_changes(repo, base, head).await,
        }
    }

    async fn pull_diff_stats(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<DiffFileStat>> {
        match self {
            Self::Github(f) => f.pull_diff_stats(repo, number, base, head).await,
            Self::Forgejo(f) => f.pull_diff_stats(repo, number, base, head).await,
        }
    }

    async fn pull_tier_diff(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<TierDiff> {
        match self {
            Self::Github(f) => f.pull_tier_diff(repo, number, base, head).await,
            Self::Forgejo(f) => f.pull_tier_diff(repo, number, base, head).await,
        }
    }

    async fn pull_patches(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<FilePatch>> {
        match self {
            Self::Github(f) => f.pull_patches(repo, number, base, head).await,
            Self::Forgejo(f) => f.pull_patches(repo, number, base, head).await,
        }
    }

    async fn pr_files(&self, repo: &str, number: u64) -> Result<Vec<PrFile>> {
        match self {
            Self::Github(f) => f.pr_files(repo, number).await,
            Self::Forgejo(f) => f.pr_files(repo, number).await,
        }
    }

    async fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        match self {
            Self::Github(f) => f.pr_diff(repo, number).await,
            Self::Forgejo(f) => f.pr_diff(repo, number).await,
        }
    }

    async fn open_pr_heads(&self, repo: &str) -> Result<Vec<OpenPrHead>> {
        match self {
            Self::Github(f) => f.open_pr_heads(repo).await,
            Self::Forgejo(f) => f.open_pr_heads(repo).await,
        }
    }

    async fn unlanded_commits(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<BTreeSet<String>> {
        match self {
            Self::Github(f) => f.unlanded_commits(repo, base, head).await,
            Self::Forgejo(f) => f.unlanded_commits(repo, base, head).await,
        }
    }

    async fn is_ancestor(&self, repo: &str, ancestor: &str, descendant: &str) -> Result<bool> {
        match self {
            Self::Github(f) => f.is_ancestor(repo, ancestor, descendant).await,
            Self::Forgejo(f) => f.is_ancestor(repo, ancestor, descendant).await,
        }
    }

    async fn review_threads(&self, repo: &str, number: u64) -> Result<Vec<ReviewThread>> {
        match self {
            Self::Github(f) => f.review_threads(repo, number).await,
            Self::Forgejo(f) => f.review_threads(repo, number).await,
        }
    }

    async fn commit_checks(&self, repo: &str, head: &str) -> Result<Vec<CheckRun>> {
        match self {
            Self::Github(f) => f.commit_checks(repo, head).await,
            Self::Forgejo(f) => f.commit_checks(repo, head).await,
        }
    }

    async fn closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        match self {
            Self::Github(f) => f.closing_issues(repo, number).await,
            Self::Forgejo(f) => f.closing_issues(repo, number).await,
        }
    }

    async fn verified_closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        match self {
            Self::Github(f) => f.verified_closing_issues(repo, number).await,
            Self::Forgejo(f) => f.verified_closing_issues(repo, number).await,
        }
    }

    async fn issue_labels(&self, issue: &IssueRef) -> Result<Option<Vec<String>>> {
        match self {
            Self::Github(f) => f.issue_labels(issue).await,
            Self::Forgejo(f) => f.issue_labels(issue).await,
        }
    }

    async fn tier_issue(&self, issue: &IssueRef) -> Result<Option<TierIssue>> {
        match self {
            Self::Github(f) => f.tier_issue(issue).await,
            Self::Forgejo(f) => f.tier_issue(issue).await,
        }
    }

    async fn label_history(&self, issue: &IssueRef, label: &str) -> Result<Vec<LabelHistoryEntry>> {
        match self {
            Self::Github(f) => f.label_history(issue, label).await,
            Self::Forgejo(f) => f.label_history(issue, label).await,
        }
    }

    async fn tier_pull(&self, repo: &str, number: u64) -> Result<TierPullSnapshot> {
        match self {
            Self::Github(f) => f.tier_pull(repo, number).await,
            Self::Forgejo(f) => f.tier_pull(repo, number).await,
        }
    }

    async fn is_version_only_bump(
        &self,
        repo: &str,
        base: &str,
        head: &str,
        branch: &str,
    ) -> Result<bool> {
        match self {
            Self::Github(f) => f.is_version_only_bump(repo, base, head, branch).await,
            Self::Forgejo(f) => f.is_version_only_bump(repo, base, head, branch).await,
        }
    }

    async fn is_closed_issue(&self, repo: &str, number: u64) -> Result<bool> {
        match self {
            Self::Github(f) => f.is_closed_issue(repo, number).await,
            Self::Forgejo(f) => f.is_closed_issue(repo, number).await,
        }
    }

    async fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        match self {
            Self::Github(f) => f.issue_comments(repo, number).await,
            Self::Forgejo(f) => f.issue_comments(repo, number).await,
        }
    }

    async fn review_activity(
        &self,
        repo: &str,
        number: u64,
        reviews: bool,
    ) -> Result<ReviewActivity> {
        match self {
            Self::Github(f) => f.review_activity(repo, number, reviews).await,
            Self::Forgejo(f) => f.review_activity(repo, number, reviews).await,
        }
    }

    async fn post_comment(&self, repo: &str, number: u64, body: &str) -> Result<()> {
        match self {
            Self::Github(f) => f.post_comment(repo, number, body).await,
            Self::Forgejo(f) => f.post_comment(repo, number, body).await,
        }
    }

    async fn update_branch(&self, repo: &str, number: u64, expected_head: &str) -> Result<()> {
        match self {
            Self::Github(f) => f.update_branch(repo, number, expected_head).await,
            Self::Forgejo(f) => f.update_branch(repo, number, expected_head).await,
        }
    }

    async fn owner_reviews(
        &self,
        target: &LandingTarget,
        with_publication_times: bool,
    ) -> Result<Vec<PullReview>> {
        match self {
            Self::Github(f) => f.owner_reviews(target, with_publication_times).await,
            Self::Forgejo(f) => f.owner_reviews(target, with_publication_times).await,
        }
    }

    async fn landing_pull(&self, target: &LandingTarget) -> Result<LandingPullSnapshot> {
        match self {
            Self::Github(f) => f.landing_pull(target).await,
            Self::Forgejo(f) => f.landing_pull(target).await,
        }
    }

    async fn landing_merge_ready(
        &self,
        repo: &str,
        pr: &PullRequest,
        main: &str,
        head: &str,
    ) -> Result<bool> {
        match self {
            Self::Github(f) => f.landing_merge_ready(repo, pr, main, head).await,
            Self::Forgejo(f) => f.landing_merge_ready(repo, pr, main, head).await,
        }
    }

    async fn merge_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> Result<(Submission, LandingAttempt)> {
        match self {
            Self::Github(f) => f.merge_at_head(target, main, guard, checks).await,
            Self::Forgejo(f) => f.merge_at_head(target, main, guard, checks).await,
        }
    }

    async fn finish_landing(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        attempt: LandingAttempt,
        result: &Merge,
    ) -> Result<()> {
        match self {
            Self::Github(f) => f.finish_landing(target, guard, attempt, result).await,
            Self::Forgejo(f) => f.finish_landing(target, guard, attempt, result).await,
        }
    }

    async fn poll_merge(&self, repo: &str, number: u64, request_id: &str) -> Result<MergePoll> {
        match self {
            Self::Github(f) => f.poll_merge(repo, number, request_id).await,
            Self::Forgejo(f) => f.poll_merge(repo, number, request_id).await,
        }
    }

    async fn resume_landing(&self, target: &LandingTarget, guard: Guard<'_>) -> Result<bool> {
        match self {
            Self::Github(f) => f.resume_landing(target, guard).await,
            Self::Forgejo(f) => Box::pin(f.resume_landing(target, guard)).await,
        }
    }

    async fn open_pull_evidence(&self, repo: &str) -> Result<Vec<OpenPullEvidence>> {
        match self {
            Self::Github(f) => f.open_pull_evidence(repo).await,
            Self::Forgejo(f) => f.open_pull_evidence(repo).await,
        }
    }

    async fn head_commit(&self, repo: &str, sha: &str) -> Result<Option<HeadCommit>> {
        match self {
            Self::Github(f) => f.head_commit(repo, sha).await,
            Self::Forgejo(f) => f.head_commit(repo, sha).await,
        }
    }

    async fn issue(&self, repo: &str, number: u64) -> Result<Option<IssueSummary>> {
        match self {
            Self::Github(f) => f.issue(repo, number).await,
            Self::Forgejo(f) => f.issue(repo, number).await,
        }
    }

    async fn branch_pulls(
        &self,
        repo: &str,
        branch: &str,
        which: BranchPulls,
    ) -> Result<Vec<BranchPull>> {
        match self {
            Self::Github(f) => f.branch_pulls(repo, branch, which).await,
            Self::Forgejo(f) => f.branch_pulls(repo, branch, which).await,
        }
    }

    async fn open_pulls(&self, repo: &str) -> Result<Vec<OpenPull>> {
        match self {
            Self::Github(f) => f.open_pulls(repo).await,
            Self::Forgejo(f) => f.open_pulls(repo).await,
        }
    }

    async fn comment_records(&self, repo: &str, number: u64) -> Result<Vec<CommentRecord>> {
        match self {
            Self::Github(f) => f.comment_records(repo, number).await,
            Self::Forgejo(f) => f.comment_records(repo, number).await,
        }
    }

    async fn pull_identity(&self, repo: &str, number: u64) -> Result<PullIdentity> {
        match self {
            Self::Github(f) => f.pull_identity(repo, number).await,
            Self::Forgejo(f) => f.pull_identity(repo, number).await,
        }
    }

    async fn merged_pulls_holding(&self, repo: &str, sha: &str) -> Result<Vec<MergedPull>> {
        match self {
            Self::Github(f) => f.merged_pulls_holding(repo, sha).await,
            Self::Forgejo(f) => f.merged_pulls_holding(repo, sha).await,
        }
    }

    async fn gitlink(&self, repo: &str, path: &str, rev: &str) -> Result<Option<String>> {
        match self {
            Self::Github(f) => f.gitlink(repo, path, rev).await,
            Self::Forgejo(f) => f.gitlink(repo, path, rev).await,
        }
    }

    async fn config_main_head(&self, repo: &str) -> Result<String> {
        match self {
            Self::Github(f) => f.config_main_head(repo).await,
            Self::Forgejo(f) => f.config_main_head(repo).await,
        }
    }

    async fn config_commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        match self {
            Self::Github(f) => f.config_commit_parents(repo, sha).await,
            Self::Forgejo(f) => f.config_commit_parents(repo, sha).await,
        }
    }

    async fn paths_at(&self, repo: &str, rev: &str) -> Result<Vec<String>> {
        match self {
            Self::Github(f) => f.paths_at(repo, rev).await,
            Self::Forgejo(f) => f.paths_at(repo, rev).await,
        }
    }

    async fn file_at(&self, repo: &str, path: &str, rev: &str) -> Result<Option<RepoFile>> {
        match self {
            Self::Github(f) => f.file_at(repo, path, rev).await,
            Self::Forgejo(f) => f.file_at(repo, path, rev).await,
        }
    }

    async fn moved_past(&self, repo: &str, merge: &str, tip: &str) -> Result<bool> {
        match self {
            Self::Github(f) => f.moved_past(repo, merge, tip).await,
            Self::Forgejo(f) => f.moved_past(repo, merge, tip).await,
        }
    }

    async fn inline_comments(&self, repo: &str, number: u64) -> Result<Vec<InlineComment>> {
        match self {
            Self::Github(f) => f.inline_comments(repo, number).await,
            Self::Forgejo(f) => f.inline_comments(repo, number).await,
        }
    }
}

/// Wraps any [`Forge`] so that the landing guard checks the lease and hold before every call.
pub struct Guarded<'a, F> {
    forge: &'a F,
    guard: Guard<'a>,
}

impl<'a, F> Guarded<'a, F> {
    pub fn new(forge: &'a F, guard: Guard<'a>) -> Self {
        Self { forge, guard }
    }

    pub(super) fn forge(&self) -> &'a F {
        self.forge
    }

    pub(super) fn guard(&self) -> &Guard<'a> {
        &self.guard
    }
}

impl<F: Forge> Forge for Guarded<'_, F> {
    fn git_read_token(&self) -> Option<&str> {
        self.forge.git_read_token()
    }

    fn commit_url(&self, repo: &str, head: &str) -> String {
        self.forge.commit_url(repo, head)
    }

    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String {
        self.forge.check_url(repo, head, check)
    }

    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        self.forge.pr_files_url(repo, number)
    }

    async fn fetch_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        self.guard.check("reading pull request").await?;
        self.forge.fetch_pr(repo, number).await
    }

    async fn pull_source(&self, repo: &str, number: u64) -> Result<PullSource> {
        self.guard.check("reading pull request").await?;
        self.forge.pull_source(repo, number).await
    }

    async fn land_pull(&self, repo: &str, number: u64) -> Result<LandPull> {
        self.guard.check("reading pull request").await?;
        self.forge.land_pull(repo, number).await
    }

    async fn pull_times(&self, repo: &str, number: u64) -> Result<PullTimes> {
        self.guard.check("reading pull request times").await?;
        self.forge.pull_times(repo, number).await
    }

    async fn main_head(&self, repo: &str) -> Result<String> {
        self.guard.check("reading main head").await?;
        self.forge.main_head(repo).await
    }

    async fn main_head_if_present(&self, repo: &str) -> Result<Option<String>> {
        self.guard.check("reading main head").await?;
        self.forge.main_head_if_present(repo).await
    }

    async fn landing_main_head(&self, repo: &str) -> Result<String> {
        self.guard.check("reading the landing target").await?;
        self.forge.landing_main_head(repo).await
    }

    async fn commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        self.guard.check("reading commit parents").await?;
        self.forge.commit_parents(repo, sha).await
    }

    async fn commit_meta(&self, repo: &str, sha: &str) -> Result<Option<CommitMeta>> {
        self.guard.check("reading the landing target").await?;
        self.forge.commit_meta(repo, sha).await
    }

    async fn commits_behind(&self, repo: &str, head: &str, base: &str) -> Result<u64> {
        self.guard.check("comparing commits").await?;
        self.forge.commits_behind(repo, head, base).await
    }

    async fn landing_commit_messages(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        self.guard.check("reading comparison commits").await?;
        self.forge.landing_commit_messages(repo, base, head).await
    }

    async fn compare_files(&self, repo: &str, base: &str, head: &str) -> Result<Vec<String>> {
        self.guard.check("comparing changed files").await?;
        self.forge.compare_files(repo, base, head).await
    }

    async fn compare_changes(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>> {
        self.guard.check("comparing changed files").await?;
        self.forge.compare_changes(repo, base, head).await
    }

    async fn pull_diff_stats(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<DiffFileStat>> {
        self.guard.check("comparing diff stats").await?;
        self.forge.pull_diff_stats(repo, number, base, head).await
    }

    async fn pull_tier_diff(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<TierDiff> {
        self.guard.check("comparing diff stats").await?;
        self.forge.pull_tier_diff(repo, number, base, head).await
    }

    async fn pull_patches(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<FilePatch>> {
        self.guard.check("reading pull request patches").await?;
        self.forge.pull_patches(repo, number, base, head).await
    }

    async fn pr_files(&self, repo: &str, number: u64) -> Result<Vec<PrFile>> {
        self.guard.check("reading pull request files").await?;
        self.forge.pr_files(repo, number).await
    }

    async fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        self.guard.check("reading pull request diff").await?;
        self.forge.pr_diff(repo, number).await
    }

    async fn open_pr_heads(&self, repo: &str) -> Result<Vec<OpenPrHead>> {
        self.guard.check("reading open pull requests").await?;
        self.forge.open_pr_heads(repo).await
    }

    async fn unlanded_commits(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<BTreeSet<String>> {
        self.guard.check("reading unlanded commits").await?;
        self.forge.unlanded_commits(repo, base, head).await
    }

    async fn is_ancestor(&self, repo: &str, ancestor: &str, descendant: &str) -> Result<bool> {
        self.guard.check("checking commit ancestry").await?;
        self.forge.is_ancestor(repo, ancestor, descendant).await
    }

    async fn review_threads(&self, repo: &str, number: u64) -> Result<Vec<ReviewThread>> {
        self.guard.check("reading review threads").await?;
        self.forge.review_threads(repo, number).await
    }

    async fn commit_checks(&self, repo: &str, head: &str) -> Result<Vec<CheckRun>> {
        self.guard.check("reading commit checks").await?;
        self.forge.commit_checks(repo, head).await
    }

    async fn closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        self.guard.check("reading closing issues").await?;
        self.forge.closing_issues(repo, number).await
    }

    async fn verified_closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        self.guard.check("reading closing issues").await?;
        self.forge.verified_closing_issues(repo, number).await
    }

    async fn issue_labels(&self, issue: &IssueRef) -> Result<Option<Vec<String>>> {
        self.guard.check("reading issue labels").await?;
        self.forge.issue_labels(issue).await
    }

    async fn tier_issue(&self, issue: &IssueRef) -> Result<Option<TierIssue>> {
        self.guard.check("reading issue details").await?;
        self.forge.tier_issue(issue).await
    }

    async fn label_history(&self, issue: &IssueRef, label: &str) -> Result<Vec<LabelHistoryEntry>> {
        self.guard.check("reading issue label history").await?;
        self.forge.label_history(issue, label).await
    }

    async fn tier_pull(&self, repo: &str, number: u64) -> Result<TierPullSnapshot> {
        self.guard.check("reading pull request for tier").await?;
        self.forge.tier_pull(repo, number).await
    }

    async fn is_version_only_bump(
        &self,
        repo: &str,
        base: &str,
        head: &str,
        branch: &str,
    ) -> Result<bool> {
        self.guard.check("checking release bump changes").await?;
        self.forge
            .is_version_only_bump(repo, base, head, branch)
            .await
    }

    async fn is_closed_issue(&self, repo: &str, number: u64) -> Result<bool> {
        self.guard.check("reading issue state").await?;
        self.forge.is_closed_issue(repo, number).await
    }

    async fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        self.guard.check("reading issue comments").await?;
        self.forge.issue_comments(repo, number).await
    }

    async fn review_activity(
        &self,
        repo: &str,
        number: u64,
        reviews: bool,
    ) -> Result<ReviewActivity> {
        self.guard.check("reading the review record").await?;
        self.forge.review_activity(repo, number, reviews).await
    }

    async fn post_comment(&self, repo: &str, number: u64, body: &str) -> Result<()> {
        self.guard.check("posting comment").await?;
        self.forge.post_comment(repo, number, body).await
    }

    async fn update_branch(&self, repo: &str, number: u64, expected_head: &str) -> Result<()> {
        self.guard.check("updating pull request branch").await?;
        self.forge.update_branch(repo, number, expected_head).await
    }

    async fn owner_reviews(
        &self,
        target: &LandingTarget,
        with_publication_times: bool,
    ) -> Result<Vec<PullReview>> {
        self.guard.check("reading the landing target").await?;
        self.forge
            .owner_reviews(target, with_publication_times)
            .await
    }

    async fn landing_pull(&self, target: &LandingTarget) -> Result<LandingPullSnapshot> {
        self.guard.check("reading the landing target").await?;
        self.forge.landing_pull(target).await
    }

    async fn landing_merge_ready(
        &self,
        repo: &str,
        pr: &PullRequest,
        main: &str,
        head: &str,
    ) -> Result<bool> {
        self.guard.check("checking landing readiness").await?;
        self.forge.landing_merge_ready(repo, pr, main, head).await
    }

    async fn merge_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> Result<(Submission, LandingAttempt)> {
        self.guard.check("writing the gated landing").await?;
        self.forge.merge_at_head(target, main, guard, checks).await
    }

    async fn finish_landing(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        attempt: LandingAttempt,
        result: &Merge,
    ) -> Result<()> {
        self.guard.check("finishing landing").await?;
        self.forge
            .finish_landing(target, guard, attempt, result)
            .await
    }

    async fn poll_merge(&self, repo: &str, number: u64, request_id: &str) -> Result<MergePoll> {
        self.guard.check("polling merge status").await?;
        self.forge.poll_merge(repo, number, request_id).await
    }

    async fn resume_landing(&self, target: &LandingTarget, guard: Guard<'_>) -> Result<bool> {
        self.guard.check("finishing an earlier landing").await?;
        self.forge.resume_landing(target, guard).await
    }

    async fn open_pull_evidence(&self, repo: &str) -> Result<Vec<OpenPullEvidence>> {
        self.guard.check("reading open pull requests").await?;
        self.forge.open_pull_evidence(repo).await
    }

    async fn head_commit(&self, repo: &str, sha: &str) -> Result<Option<HeadCommit>> {
        self.guard.check("reading a commit").await?;
        self.forge.head_commit(repo, sha).await
    }

    async fn issue(&self, repo: &str, number: u64) -> Result<Option<IssueSummary>> {
        self.guard.check("reading issue details").await?;
        self.forge.issue(repo, number).await
    }

    async fn branch_pulls(
        &self,
        repo: &str,
        branch: &str,
        which: BranchPulls,
    ) -> Result<Vec<BranchPull>> {
        self.guard.check("reading branch pull requests").await?;
        self.forge.branch_pulls(repo, branch, which).await
    }

    async fn open_pulls(&self, repo: &str) -> Result<Vec<OpenPull>> {
        self.guard.check("reading open pull requests").await?;
        self.forge.open_pulls(repo).await
    }

    async fn comment_records(&self, repo: &str, number: u64) -> Result<Vec<CommentRecord>> {
        self.guard.check("reading issue comments").await?;
        self.forge.comment_records(repo, number).await
    }

    async fn pull_identity(&self, repo: &str, number: u64) -> Result<PullIdentity> {
        self.guard.check("reading pull request").await?;
        self.forge.pull_identity(repo, number).await
    }

    async fn merged_pulls_holding(&self, repo: &str, sha: &str) -> Result<Vec<MergedPull>> {
        self.guard.check("reading pull requests").await?;
        self.forge.merged_pulls_holding(repo, sha).await
    }

    async fn gitlink(&self, repo: &str, path: &str, rev: &str) -> Result<Option<String>> {
        self.guard.check("reading a submodule pin").await?;
        self.forge.gitlink(repo, path, rev).await
    }

    async fn config_main_head(&self, repo: &str) -> Result<String> {
        self.guard.check("reading main").await?;
        self.forge.config_main_head(repo).await
    }

    async fn config_commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        self.guard.check("reading commit parents").await?;
        self.forge.config_commit_parents(repo, sha).await
    }

    async fn paths_at(&self, repo: &str, rev: &str) -> Result<Vec<String>> {
        self.guard.check("listing repository files").await?;
        self.forge.paths_at(repo, rev).await
    }

    async fn file_at(&self, repo: &str, path: &str, rev: &str) -> Result<Option<RepoFile>> {
        self.guard.check("reading a repository file").await?;
        self.forge.file_at(repo, path, rev).await
    }

    async fn moved_past(&self, repo: &str, merge: &str, tip: &str) -> Result<bool> {
        self.guard.check("comparing main").await?;
        self.forge.moved_past(repo, merge, tip).await
    }

    async fn inline_comments(&self, repo: &str, number: u64) -> Result<Vec<InlineComment>> {
        self.guard.check("reading inline review comments").await?;
        self.forge.inline_comments(repo, number).await
    }
}
