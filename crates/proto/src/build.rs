//! Wire types of builds (docs/build.md): the `build` job a builder takes, the summary it
//! returns in a `receipt` and keeps in `HGL_BUILD/run.<id>`, and the builder record in
//! `HGL_HOSTS/builder.<label>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{ProtoError, Seat};

/// Recipes (`recipe.<repo>`, versioned) and run summaries (`run.<id>`).
pub const KV_BUILD: &str = "HGL_BUILD";
/// Local build verdicts.
pub const KV_VERDICTS: &str = "HGL_VERDICTS";
/// Summary and warm-job format version.
pub const BUILD_VERSION: u32 = 1;
/// Cold-job format version. An older builder rejects it instead of ignoring `cold` and
/// recording a warm build as the cold verdict (hgl-ai#1066).
pub const COLD_BUILD_VERSION: u32 = 2;
/// Worktree-job format version (hgl-ai#1321). An older builder rejects it instead of
/// ignoring `worktree` and building a pushed commit of the same name, or a stale one.
pub const WORKTREE_BUILD_VERSION: u32 = 3;
/// An older builder must refuse an explicit trigger it would otherwise ignore.
pub const TRIGGER_BUILD_VERSION: u32 = 4;
/// Explicit full-suite or named-step jobs. Older builders must refuse these.
pub const EXPLICIT_BUILD_VERSION: u32 = 5;
/// Full release build of a pushed commit, with a protected reply.
pub const RELEASE_BUILD_VERSION: u32 = EXPLICIT_BUILD_VERSION;
/// Older movers and builders must reject jobs whose protection they would lose.
pub const MEASUREMENT_BUILD_VERSION: u32 = 6;
/// Longest host-local worktree source path a job may carry.
pub const MAX_WORKTREE_SOURCE: usize = 1024;
/// Prefix distinguishing builder records from bridge and legacy host records in `HGL_HOSTS`.
pub const BUILDER_PREFIX: &str = "builder.";
/// Prefix of durable completion evidence keys in `HGL_BUILD` (`completion.<delivery>`,
/// hgl-ai#1362).
pub const COMPLETION_PREFIX: &str = "completion.";
/// Pattern of durable completion evidence keys in `HGL_BUILD` (hgl-ai#1362).
pub const COMPLETION_KEYS: &str = "completion.>";
/// Format version of builder-written `HGL_BUILD/completion.<delivery>` records (hgl-ai#1383).
pub const BUILD_COMPLETION_VERSION: u32 = 1;
/// Format version of coordinator `hgl.notes.build-recovery.<recipient>` envelopes (hgl-ai#1383).
pub const BUILD_RECOVERY_VERSION: u32 = 1;
pub const TRAIN_BUILD_PREFIX: &str = "train.build.";

/// The checkout commit and digest of the file the turn wants to import. The bridge
/// supplies the task and seat, and reads the bytes independently from the forge.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRecipe {
    pub head: String,
    pub digest: String,
    pub repo: Option<String>,
}

/// A review import without a checkout. The bridge supplies the controller seat
/// and the lander reads the recipe at this commit from the forge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrRecipe {
    /// Repository whose recipe will be staged.
    pub repo: String,
    /// Repository containing the pull request, when different from `repo`.
    pub source_repo: Option<String>,
    pub pr: u64,
    pub head: String,
}

impl PrRecipe {
    pub fn source_repo(&self) -> &str {
        self.source_repo.as_deref().unwrap_or(&self.repo)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImportedRecipe {
    pub repo: String,
    pub revision: u64,
}

string_enum!(
    /// Build platforms, named as `std::env::consts::OS` names them.
    Platform, "platform", { Linux => "linux", Macos => "macos", Windows => "windows" });

impl Platform {
    /// The platform this binary runs on, if it is one of the three.
    pub fn current() -> Option<Platform> {
        std::env::consts::OS.parse().ok()
    }
}

/// How a whole build ended, or where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildStatus {
    /// Sent to a builder, not started.
    Queued,
    /// Read-time projection while the builder holds a sleep reservation.
    Paused,
    Running,
    Pass,
    Fail,
    /// A prerequisite is missing (an SDK, a tool, the head, the remote): nothing was judged.
    NotRun,
    /// Stopped before the end (a signal, a builder shutting down).
    Stopped,
}

/// The bounded, non-judging reasons a running build may be asked to stop for.
pub fn requested_stop(reason: &str) -> bool {
    reason
        .strip_prefix("cancelled by ")
        .is_some_and(|s| Seat::new(s).is_ok())
        || reason
            .strip_prefix("superseded by a Ready at ")
            .is_some_and(|h| h.len() == 12 && h.bytes().all(|c| c.is_ascii_hexdigit()))
}

impl BuildStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BuildStatus::Queued => "queued",
            BuildStatus::Paused => "paused",
            BuildStatus::Running => "running",
            BuildStatus::Pass => "pass",
            BuildStatus::Fail => "fail",
            BuildStatus::NotRun => "not-run",
            BuildStatus::Stopped => "stopped",
        }
    }
    pub fn is_final(self) -> bool {
        !matches!(
            self,
            BuildStatus::Queued | BuildStatus::Running | BuildStatus::Paused
        )
    }
    /// Exit status of `hgl-ai build run|wait` (docs/build.md BUILD-4): 0 pass, 1 fail,
    /// 3 not run.
    pub fn exit_code(self) -> i32 {
        match self {
            BuildStatus::Pass => 0,
            BuildStatus::NotRun => 3,
            _ => 1,
        }
    }
}

impl std::fmt::Display for BuildStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How one step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepStatus {
    Running,
    Pass,
    Fail,
    /// A need is missing; the step did not start.
    NotRun,
    /// Omitted by selection, or because an earlier step failed or did not pass.
    Skipped,
    Stopped,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Running => "running",
            StepStatus::Pass => "pass",
            StepStatus::Fail => "fail",
            StepStatus::NotRun => "not-run",
            StepStatus::Skipped => "skipped",
            StepStatus::Stopped => "stopped",
        }
    }
}

/// Why a step with a path filter was selected or skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepSelection {
    Unrelated,
    Matched,
    Unnamed,
    Unavailable,
    Required,
    Full,
    ReleaseTag,
    WorkflowDispatch,
    Nightly,
}

impl StepSelection {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Unrelated => "no changed paths matched",
            Self::Matched => "changed paths matched",
            Self::Unnamed => "a changed path no step or inert pattern names",
            Self::Unavailable => "changed paths unavailable",
            Self::Required => "required by a selected step",
            Self::Full => "full build",
            Self::ReleaseTag => "release tag",
            Self::WorkflowDispatch => "workflow dispatch",
            Self::Nightly => "nightly build",
        }
    }
}

/// Why a step with a trigger selector (`on`) was skipped (hgl-ai#1385).
/// Stored separately from [`StepSelection`] so older summary readers ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TriggerSkip {
    MainOnly,
    ReleaseOnly,
    MainReleaseOnly,
    TriggerMismatch,
}

impl TriggerSkip {
    pub fn reason(self) -> &'static str {
        match self {
            Self::MainOnly => "main only",
            Self::ReleaseOnly => "release only",
            Self::MainReleaseOnly => "main/release only",
            Self::TriggerMismatch => "not selected for this trigger",
        }
    }
}

/// Per-step ccache outcomes, independent of Cargo freshness.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CxxStats {
    /// First-parent main commit selected for the step, even if all calls bypass ccache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<String>,
    pub hits: u32,
    pub misses: u32,
    pub uncacheable: u32,
    /// Absent on older builders and when the log cannot account for every call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<CxxUncacheable>,
}

/// Mutually exclusive counts summing to `CxxStats::uncacheable`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CxxUncacheable {
    /// Explicit request, regardless of whether the compiler loaded the PCH.
    pub explicit_pch: u32,
    /// GCC emitted a positive pch_preprocess marker.
    pub implicit_pch: u32,
    pub other_bypass: u32,
    /// Uncacheable calls handled by ccache itself.
    pub ccache: u32,
}

/// The failed execution preceding a retry. Its log is addressed as STEP@first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedAttempt {
    pub exit: Option<i32>,
    pub reason: Option<String>,
    pub wall_ms: u64,
    pub log_bytes: u64,
    pub errors: u64,
    pub warnings: u64,
    pub artifacts: Vec<String>,
}

/// One step of a run. Status and diagnostics describe the final attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSummary {
    pub name: String,
    pub status: StepStatus,
    /// Per-attempt timeout from the dispatched command, including file recipes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_limit_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_attempt: Option<Box<FailedAttempt>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flaky: bool,
    /// One-based position in the selected recipe plan, including skipped steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default)]
    pub wall_ms: u64,
    /// From the start of this build to launch, absent for unstarted steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_offset_ms: Option<u64>,
    /// Time spent awaiting step admission after prerequisites were satisfied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_wait_ms: Option<u64>,
    /// Pooled dispatch grant, before smaller recipe environment limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<usize>,
    /// CMAKE_BUILD_PARALLEL_LEVEL exported at dispatch when below the grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmake_jobs: Option<usize>,
    /// User and system time of the step's process tree, where measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_bytes: Option<u64>,
    /// The memory cap it ran under; `None` where there is none (a Windows remote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_bytes: Option<u64>,
    /// `hit`, `partial` or `miss`, where the parser can tell (cargo's fresh artifacts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cxx_cache: Option<CxxStats>,
    /// `memory` or `time` when a cap ended it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
    /// Why it did not run, or what stopped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Why the path policy selected or omitted this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<StepSelection>,
    /// Why the trigger selector (`on`) omitted this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_skip: Option<TriggerSkip>,
    /// How many changed paths an iteration build gave the step to choose its own tests
    /// from (hgl-ai#1698). Never on a gate build; a summary with one is no verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_paths: Option<u32>,
    /// The step's log (stdout and stderr together), which byte ranges refer to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    #[serde(default)]
    pub log_bytes: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub warnings: u64,
    /// Artifacts kept, relative to the run's log directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
}

pub const HOST_OOM: &str = "host out of memory";

impl StepSummary {
    pub fn new(name: impl Into<String>, status: StepStatus) -> Self {
        StepSummary {
            name: name.into(),
            status,
            time_limit_secs: None,
            first_attempt: None,
            flaky: false,
            index: None,
            exit: None,
            wall_ms: 0,
            admission_wait_ms: None,
            jobs: None,
            cmake_jobs: None,
            start_offset_ms: None,
            cpu_ms: None,
            peak_bytes: None,
            cap_bytes: None,
            cache: None,
            cxx_cache: None,
            limit: None,
            reason: None,
            selection: None,
            trigger_skip: None,
            changed_paths: None,
            log: None,
            log_bytes: 0,
            errors: 0,
            warnings: 0,
            artifacts: Vec::new(),
        }
    }
}

/// An error or warning, deduplicated (`count` occurrences), with its byte range
/// `[start, end)` in the step's log (or in `source`, an artifact the parser read).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diag {
    pub step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    #[serde(default = "one")]
    pub count: u64,
    pub start: u64,
    pub end: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

fn one() -> u64 {
    1
}

/// A failing test with its assertion or panic message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestFailure {
    pub step: String,
    pub name: String,
    pub message: String,
    pub start: u64,
    pub end: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tests {
    pub passed: u64,
    pub failed: u64,
    pub skipped: u64,
    /// The first failures (bounded); `failed` counts all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<TestFailure>,
}

/// Why a build did not run, where the prose in [`Summary::reason`] is not enough for a
/// consumer to tell a request error from a builder failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotRunCause {
    /// The request selected a step the recipe does not define, or that cannot run on the
    /// builder's platform. The requester changes the request; it is not a builder fault.
    InvalidRequest,
}

/// Whether a builder job built in a slot its change had kept (hgl-ai#1065).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SlotUse {
    /// In the change's slot, kept from an earlier build of the change on this builder.
    Warm,
    /// From scratch: explicitly requested, or the builder held no idle slot of the change.
    Cold,
}

impl SlotUse {
    pub fn as_str(self) -> &'static str {
        match self {
            SlotUse::Warm => "warm",
            SlotUse::Cold => "cold",
        }
    }
}

/// A previous execution under the same claim. Diagnostic only. The winning
/// execution's steps, test counts and tree stay at the top level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildAttempt {
    pub number: u32,
    /// Builder label serving this attempt's retained logs, even after a move.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    pub started_at: String,
    pub ended_at: String,
    pub wall_ms: u64,
    pub tree: Option<String>,
    pub total_steps: Option<u32>,
    pub steps: Vec<AttemptStep>,
}

/// Keep typed measurements, never host paths, artifacts or free-form output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptStep {
    pub name: String,
    pub index: Option<u32>,
    pub status: StepStatus,
    pub exit: Option<i32>,
    pub wall_ms: u64,
    pub start_offset_ms: Option<u64>,
    pub admission_wait_ms: Option<u64>,
    pub errors: u64,
    pub warnings: u64,
    pub log_bytes: Option<u64>,
    pub first_log_bytes: Option<u64>,
}

/// What a build reports (BUILD-4): in `summary.json`, a `receipt` body and `run.<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub v: u32,
    pub id: String,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// For a worktree snapshot, the commit it was made from (`head` is the
    /// immutable snapshot commit). Other builds use `head` directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_head: Option<String>,
    /// The prepared checkout, including any local merge made by a builder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_sha: Option<String>,
    /// Root tree of the prepared checkout commit, before any recipe steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The commit `base` resolved to when the checkout merged `head` onto it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    /// Root tree of `base_sha`: what a step that compares against the base read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_tree: Option<String>,
    /// The tree had uncommitted changes (a local run).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dirty: bool,
    /// Label of the builder or host that ran it.
    pub host: String,
    pub platform: Platform,
    /// `local`, or `ssh` for a remote driven by a proxy builder.
    pub executor: String,
    /// The proxy builder that drove a remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
    /// Pull request or issue number the job builds (`BuildJob::issue`, when nonzero).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// This run belongs to a builder inbox (including a native builder).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builder_job: bool,
    /// A builder job's start: warm in its change's slot, or cold (hgl-ai#1065). `None`
    /// for a local run and until the builder has checked it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SlotUse>,
    /// A worktree build (hgl-ai#1321): the commit built is a snapshot of a role's
    /// worktree as it stands, not a pushed commit. It gives no verdict.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worktree: bool,
    /// This build ran nothing itself: it carries the result of an identical execution
    /// (BUILD-26, hgl-ai#1662).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused: Option<Reused>,
    /// Previous builder when the coordinator found free capacity on a peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reoffered_from: Option<String>,
    /// Wait before this attempt, in milliseconds. Absent for a local run or
    /// recovery without a recorded queue entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_ms: Option<u64>,
    /// A queued builder job's place in its builder's queue, 1 first (hgl-ai#1530).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<u32>,
    pub status: BuildStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What `reason` says in machine terms, where a consumer must not read prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_run_cause: Option<NotRunCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_rev: Option<u64>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub wall_ms: u64,
    /// Directory of the step logs and `summary.json`, on `host` (or `proxy`).
    pub log_dir: String,
    /// One-based builder execution. Absent on legacy records and before execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_attempts: Vec<BuildAttempt>,
    pub steps: Vec<StepSummary>,
    /// Planned steps for this build's platform (`planned.len()` in the driver).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_steps: Option<u32>,
    /// The first errors, deduplicated (bounded); `errors_total` counts all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<Diag>,
    #[serde(default)]
    pub errors_total: u64,
    #[serde(default)]
    pub tests: Tests,
    #[serde(default)]
    pub warnings_total: u64,
    /// Warnings counted by kind (a lint, a `-W` flag, a code).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub warnings: BTreeMap<String, u64>,
    /// What a running build's next step waits for at the builder's step pool
    /// (hgl-ai#2904); never on a finished build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<AdmissionWait>,
}

/// Which limit holds a step at the builder's step pool (hgl-ai#2904). Idle cores
/// size a step's jobs but never hold it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdmissionBlock {
    /// What the running steps are charged leaves too little of the pool.
    MemoryPool,
    /// MemAvailable, less the host reserve and the share of the running steps'
    /// expected growth held back (`step_growth_percent`).
    MemAvailable,
    /// An earlier request goes first: it fits, or it has waited past the backfill bound.
    Backfill,
    /// Admission is closed for now: another builder process's protected waiter during a
    /// handover, a step cleanup, or a failed ledger or memory read.
    Paused,
}

impl AdmissionBlock {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MemoryPool => "memory pool",
            Self::MemAvailable => "MemAvailable",
            Self::Backfill => "backfill block",
            Self::Paused => "admission paused",
        }
    }
}

/// A step waiting at the builder's step pool and the pool it last saw (hgl-ai#2904).
/// A figure the check did not measure is absent: its gate or sample failed, the
/// host has no MemAvailable reading or measured idle cores (macOS gives the pool
/// limit and may give a fixed CPU share), or no running step's RSS could be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionWait {
    pub step: String,
    pub reason: AdmissionBlock,
    /// What the step asks for.
    pub request_bytes: u64,
    /// For a backfill block, what the earlier request asks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead_bytes: Option<u64>,
    /// The pool's configured size.
    pub pool_bytes: u64,
    /// What the running steps are charged: their residency plus the held share of the
    /// growth still expected, or the whole grant of a step without an RSS reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged_bytes: Option<u64>,
    /// What the running steps with an RSS reading hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_bytes: Option<u64>,
    /// Running steps without an RSS reading, charged their whole grant.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unread_steps: u32,
    /// MemAvailable less the host reserve and the share of expected growth held back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_cores: Option<u32>,
    /// The admission figures in force and when they last changed (hgl-ai#3066).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub figures: Option<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Summary {
    pub fn placement(&self) -> Option<String> {
        self.reoffered_from.as_ref().map(|from| {
            format!(
                "re-offered from {} for free capacity",
                crate::redact::single_line(from, 60)
            )
        })
    }

    /// How long it has run as of `now`. A running build's record is written at step
    /// boundaries, so its `wall_ms` stands still through a long step; this counts on from
    /// `started_at` (hgl-ai#1712). In any other state, `wall_ms`.
    pub fn wall_ms_at(&self, now: chrono::DateTime<chrono::Utc>) -> u64 {
        if self.status != BuildStatus::Running {
            return self.wall_ms;
        }
        let Some(start) = crate::parse_stamp(&self.started_at) else {
            return self.wall_ms;
        };
        let since = u64::try_from((now - start).num_milliseconds()).unwrap_or(0);
        self.wall_ms.max(since)
    }

    /// Every applicable step ran as part of a full build: none was chosen or left out by
    /// its path filter (hgl-ai#1073), and no non-trigger-excluded step was skipped
    /// (hgl-ai#1385).
    pub fn ran_full(&self) -> bool {
        !self.narrowed()
            && self.steps.iter().all(|st| {
                if st.trigger_skip.is_some() {
                    st.status == StepStatus::Skipped && st.selection.is_none()
                } else {
                    st.selection
                        .is_none_or(|x| matches!(x, StepSelection::Full | StepSelection::Nightly))
                        && st.status != StepStatus::Skipped
                }
            })
    }

    /// A step chose its own tests from the changed paths (hgl-ai#1698): an iteration
    /// result, never a gate verdict and never reused as one.
    pub fn narrowed(&self) -> bool {
        self.steps.iter().any(|st| st.changed_paths.is_some())
    }

    /// Build-level reason, or the first prerequisite failure, for the gate.
    pub fn not_run_reason(&self) -> Option<String> {
        self.reason
            .as_deref()
            .and_then(bounded_verdict_reason)
            .or_else(|| {
                self.steps
                    .iter()
                    .find(|step| step.status == StepStatus::NotRun)
                    .and_then(|step| step.reason.as_deref())
                    .and_then(bounded_verdict_reason)
            })
    }
}

/// How a builder job answered from an identical execution instead of running
/// (BUILD-26, hgl-ai#1662).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReuseKind {
    /// It waited for the identical build running when it was claimed.
    Attached,
    /// A recent pass of the identical build answered it.
    Pass,
}

impl ReuseKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ReuseKind::Attached => "attached",
            ReuseKind::Pass => "pass",
        }
    }
}

/// The execution whose result a build carries (BUILD-26).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reused {
    /// The build that ran.
    pub from: String,
    /// The builder that ran it.
    pub host: String,
    pub how: ReuseKind,
}

/// Prefix of builder admission records in `HGL_BUILD` (BUILD-26, hgl-ai#1662). Under
/// [`COMPLETION_PREFIX`], so only a builder's user writes them.
pub const ADMISSION_PREFIX: &str = "completion.admit.";
/// Format version of [`Admission`].
pub const ADMISSION_VERSION: u32 = 1;

/// `completion.admit.<digest>`: the admission record of one build identity.
pub fn admission_key(identity: &str) -> String {
    format!(
        "{ADMISSION_PREFIX}{}",
        hex::encode(&Sha256::digest(identity.as_bytes())[..16])
    )
}

/// `HGL_BUILD/completion.admit.<digest>` (BUILD-26): the one execution of a build
/// identity that identical jobs follow, and its result once it ended. Written only by
/// builders, each change a compare-and-set on the revision read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Admission {
    pub v: u32,
    /// Everything the result depends on, in the builder's canonical form; the key is
    /// its digest.
    pub identity: String,
    /// The build that runs (or ran) it.
    pub leader: String,
    /// The builder running it.
    pub label: String,
    pub admitted_at: String,
    /// After this the leader is presumed gone: another job of the identity may run.
    pub until: String,
    /// The leader's final summary (bounded), once it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Box<Summary>>,
    /// The leader's builder delivery (hgl-ai#2354): only that delivery, while a
    /// handoff has not fenced it, ends the record or supplies its result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<u64>,
}

/// Maximum number of source commits in one projected build base.
pub const MAX_TRAIN_BASE: usize = 64;

/// Reproduce a projected commit on Git executors (including SSH). Git appends
/// the tree and parent arguments as positional parameters to this fixed alias.
pub fn train_commit_args<'a>(tree: &'a str, head: &'a str, ahead: &'a str) -> [&'a str; 10] {
    [
        "-c",
        "alias.hgl-train-commit=!GIT_AUTHOR_NAME=hgl-ai GIT_COMMITTER_NAME=hgl-ai GIT_AUTHOR_EMAIL=train@example.invalid GIT_COMMITTER_EMAIL=train@example.invalid GIT_AUTHOR_DATE=2000-01-01T00:00:00Z GIT_COMMITTER_DATE=2000-01-01T00:00:00Z git -c commit.gpgsign=false commit-tree",
        "hgl-train-commit",
        tree,
        "-p",
        head,
        "-p",
        ahead,
        "-m",
        "Train build base",
    ]
}

/// What started the build.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// A build of the default branch (`main`) with no pull-request head, or an
    /// unconstrained run. Runs every step, including `on = ["main", ...]`.
    #[default]
    Full,
    /// A pull-request build. Steps restricted away from pull requests (`on = ["main", "release"]`)
    /// are skipped; when `full` is false, `paths` filters are evaluated against `base`.
    PullRequest {
        base: Option<String>,
        full: bool,
    },
    ReleaseTag,
    WorkflowDispatch,
    Nightly,
    /// Only explicitly named steps, independent of event and changed paths.
    Manual,
}

/// The body of a `build` note to `builder-<label>` (BUILD-6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildJob {
    /// Keep this task build when its pull request moves to another head.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub measurement: bool,
    /// Fetchable commits used to reconstruct a projected train base, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub train_base: Vec<String>,
    pub v: u32,
    pub id: String,
    pub repo: String,
    pub head: String,
    /// Merge `head` onto this branch or commit first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Pull request number, to fetch `refs/pull/<n>/head`; 0 for none.
    #[serde(default)]
    pub issue: u64,
    /// Only these steps; all of the platform's when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<String>>,
    /// Recipe revision; the latest when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_rev: Option<u64>,
    #[serde(default)]
    pub keep_going: bool,
    /// Check out and build from scratch, leaving the change's warm slot untouched. Cold
    /// jobs use at least [`COLD_BUILD_VERSION`] so an older builder cannot ignore this request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cold: bool,
    /// A worktree build (hgl-ai#1321): `head` is a commit object made of the requester's
    /// worktree as it stands, not on `origin` and on no branch. The builder fetches it from
    /// [`BuildJob::source`]. Never with a `verdict` or `full`. Such a job uses
    /// at least [`WORKTREE_BUILD_VERSION`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worktree: bool,
    /// Explicit trigger independent of the task number. The wire name predates
    /// version 5, when only worktree jobs could specify a trigger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_trigger: Option<Trigger>,
    /// Where on the builder's host the worktree's `head` commit object is read from: the
    /// absolute path of a git directory or a bundle file ([`check_worktree_source`]).
    /// Only on a worktree build, and then required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// A gate build: write the verdict `<name>` of pull request `issue` from its result, in
    /// the warm or cold key of its head, `base` and recipe revision ([`BuildJob::verdict_key`],
    /// docs/build.md BUILD-15). Needs a pull request, a `base` commit, the current recipe's step
    /// selection, and a builder of the platform the name stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    /// A full verdict (hgl-ai#1073): every step of the recipe for the platform, none left
    /// out by its path filter. Written in its own key ([`full_verdict_key`]) and marked
    /// `scope=full`, so a pass chosen by path never counts as one. Only on a gate build.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
    /// A gate build the coordinator asked for at a pull request's Ready (hgl-ai#1741), ahead
    /// of any landing's need. Landing gates precede these, then ordinary work. Only on a gate
    /// build; a builder that does not know the field treats the job as any other.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub at_ready: bool,
    /// Where the `receipt` goes ([`reply_seat`]).
    pub reply_to: Seat,
    /// A seat that also gets the receipt, so its agent wakes when the build ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<Seat>,
    pub requester: String,
}

/// `HGL_HOSTS/builder.<label>`: a builder that takes `build` jobs, refreshed with its
/// heartbeat. For a remote driven by a proxy builder, `label` is the remote's and
/// `proxy` the proxy's host label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderRecord {
    /// Running process, absent on older heartbeats.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub running_version: String,
    /// Full commit of a stamped build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_commit: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The builder can reconstruct and verify the ordered train_base of a job.
    #[serde(default)]
    pub projected_bases: bool,
    /// Accepts version 6 measurement envelopes and isolates their execution.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub measurement_jobs: bool,
    /// Recipe reader revision, independent of the package version on development builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_schema: Option<u32>,
    #[serde(default, skip_serializing_if = "crate::Power::awake")]
    pub power: crate::Power,
    pub label: String,
    pub inbox: Seat,
    pub platform: Platform,
    #[serde(default)]
    pub arch: String,
    /// Pinned OCI manifest of a container builder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    pub executor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    pub reachable: bool,
    /// Why it is not reachable; for a reachable one, what it could not clean up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Boot time reported by the remote's OS, including the preceding boot when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_boot: Option<RemoteBoot>,
    /// This lane has stopped taking jobs for the configured restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_window: Option<RestartWindow>,
    /// The last advertised `active`, `comparison` (explicit label only), `draining` or
    /// `retired` state. `Bus::builders` projects the current `HGL_STATE` gate or its deletion
    /// over it, preserving a scheduled restart drain.
    pub state: String,
    pub slots: u32,
    pub busy: u32,
    /// How long its recent jobs waited to start (hgl-ai#1321); `None` until it has run one
    /// since it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueTime>,
    /// The build slots it holds (hgl-ai#1064), most recently used first, at most
    /// [`CHANGE_SLOTS_LISTED`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub change_slots: Vec<ChangeSlot>,
    /// Free space where its builds run, in GB (10^9 bytes), where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_gb: Option<u64>,
    /// Tools found on the lane, with their version or a PATH presence report.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub toolchains: BTreeMap<String, String>,
    /// Tools whose lookup confirmed they were absent. A tool in neither collection is
    /// unprobed, including on older builders that supplied only `toolchains`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub missing_toolchains: BTreeSet<String>,
    /// The `[builder.sdk]` key names it serves (hgl-ai#1690), never their paths. `None`:
    /// an older builder that does not report them, so its SDKs are unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdks: Option<BTreeSet<String>>,
    /// Complete installations under `hgraph-sdks` at the last probe. Absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hgraph_sdk_tags: Option<BTreeSet<String>>,
    /// SDK keys this builder can satisfy by provisioning on demand.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub provisions: BTreeSet<String>,
    pub updated_at: String,
    /// Service-manager counters for the process serving this lane, where available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts: Option<BuilderRestarts>,
    /// A handover in progress (hgl-ai#1122): the outgoing process of this builder still
    /// finishing its jobs. They count in `busy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<OutgoingBuilder>,
    /// Jobs it accepted and has not started (hgl-ai#1530), and why they wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<WaitingJobs>,
    /// A remote lane taking the remote over from the outgoing builder of a handover: it
    /// starts no job until the builds it runs under that builder's marker finish
    /// (hgl-ai#1712). Not [`Self::ready`], though reachable: a job sent to it waits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takeover_pending: bool,
    /// How a local lane runs a build's steps: in parallel, or serial and why
    /// (hgl-ai#2364). Absent for remote lanes and older builders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_mode: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBoot {
    pub at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartWindow {
    pub starts_at: chrono::DateTime<chrono::Utc>,
    pub ends_at: chrono::DateTime<chrono::Utc>,
}

impl RestartWindow {
    pub fn expects_outage(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.starts_at <= now && now < self.ends_at
    }
}

/// The outgoing process of a builder handing over to its replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingBuilder {
    pub pid: u32,
    /// Its jobs not finished yet.
    pub jobs: u32,
}

/// The jobs a builder accepted and has not started yet (hgl-ai#1530).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingJobs {
    pub jobs: u32,
    /// Why the first of them has not started, e.g. every slot busy.
    pub reason: String,
}

/// Counters scoped to one installed service slot. Launchd counts the initial launch too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "manager", rename_all = "snake_case")]
pub enum BuilderRestarts {
    Systemd { unit: String, nrestarts: u64 },
    Launchd { label: String, runs: u64 },
}

impl BuilderRestarts {
    pub fn count(&self) -> u64 {
        match self {
            Self::Systemd { nrestarts, .. } => *nrestarts,
            Self::Launchd { runs, .. } => runs.saturating_sub(1),
        }
    }
}

/// How many recent jobs [`QueueTime`] covers.
pub const QUEUE_WINDOW: usize = 32;

/// A builder's queue time over its last [`QUEUE_WINDOW`] measured starts, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueTime {
    /// Jobs it covers.
    pub jobs: u32,
    /// The latest job's wait.
    pub last_ms: u64,
    /// The mean wait, rounded down.
    pub mean_ms: u64,
    /// The longest wait.
    pub max_ms: u64,
}

impl QueueTime {
    /// The waits in `waits` (oldest first), the last [`QUEUE_WINDOW`] of them; `None` for
    /// none.
    pub fn of(waits: &[u64]) -> Option<QueueTime> {
        let waits = &waits[waits.len().saturating_sub(QUEUE_WINDOW)..];
        let last_ms = *waits.last()?;
        let sum: u128 = waits.iter().map(|w| u128::from(*w)).sum();
        Some(QueueTime {
            jobs: waits.len() as u32,
            last_ms,
            mean_ms: (sum / waits.len() as u128) as u64,
            max_ms: waits.iter().copied().max().unwrap_or_default(),
        })
    }
}

/// A builder's build slot (hgl-ai#1064): a checkout of one change of a repository, updated
/// in place across the change's heads, with its build outputs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChangeSlot {
    pub repo: String,
    /// [`change_key`].
    pub change: String,
}

impl ChangeSlot {
    /// The slot a job of `repo` at `head` for pull request `issue` (0 for none) builds in.
    pub fn of(repo: &str, issue: u64, head: &str) -> Self {
        Self {
            repo: repo.to_string(),
            change: change_key(issue, head),
        }
    }
}

/// Bound on [`BuilderRecord::change_slots`].
pub const CHANGE_SLOTS_LISTED: usize = 100;

/// The change a job builds, which names its build slot: `pr/<n>` for a pull request,
/// otherwise `head/<sha>`, the head being its own change.
pub fn change_key(issue: u64, head: &str) -> String {
    if issue > 0 {
        format!("pr/{issue}")
    } else {
        format!("head/{head}")
    }
}

impl BuilderRecord {
    /// Takes new jobs now: active, reachable, no remote takeover pending, and a slot free.
    pub fn ready(&self) -> bool {
        self.power.awake()
            && self.state == "active"
            && self.reachable
            && !self.takeover_pending
            && self.busy < self.slots
    }
}

/// `recipe.<repo>`
pub fn recipe_key(repo: &str) -> String {
    format!("recipe.{repo}")
}

/// `run.<id>`
pub fn run_key(id: &str) -> String {
    format!("run.{id}")
}

/// `completion.<delivery>` in `HGL_BUILD` (hgl-ai#1362).
pub fn completion_key(delivery: &str) -> String {
    format!("{COMPLETION_PREFIX}{delivery}")
}

/// `completion.<seq>` in `HGL_BUILD` for a `Kind::Build` delivery sequence (hgl-ai#1383).
pub fn completion_delivery_key(delivery: u64) -> String {
    completion_key(&delivery.to_string())
}

/// Lowercase 64-character SHA-256 hex digest of a committed `completion.<delivery>` payload.
pub fn completion_digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Whether `digest` is a valid 64-character lowercase SHA-256 hex string.
pub fn check_completion_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `builder.<label>` in `HGL_HOSTS`.
pub fn builder_key(label: &str) -> String {
    format!("{BUILDER_PREFIX}{label}")
}

/// The builder label of a valid `builder-<label>` inbox address (`None` for any other seat).
pub fn builder_label(seat: &Seat) -> Option<&str> {
    let label = seat.as_str().strip_prefix("builder-")?;
    (!label.is_empty() && Seat::new(label).is_ok()).then_some(label)
}

/// Whether `seat` is a valid `builder-<label>` address (never `logs-*`, `r-*`, reserved or ordinary).
pub fn is_builder_inbox(seat: &Seat) -> bool {
    builder_label(seat).is_some()
}

/// Whether `seat` is a `logs-<label>` address.
pub fn is_logs_address(seat: &Seat) -> bool {
    seat.as_str()
        .strip_prefix("logs-")
        .is_some_and(|label| !label.is_empty() && Seat::new(label).is_ok())
}

/// The build id of an `r-<id>` reply seat (`None` for any other seat).
pub fn reply_build_id(seat: &Seat) -> Option<&str> {
    let id = seat.as_str().strip_prefix("r-")?;
    check_build_id(id).ok().map(|()| id)
}

/// Whether `seat` is a valid `r-<build-id>` reply address.
pub fn is_reply_seat(seat: &Seat) -> bool {
    reply_build_id(seat).is_some()
}

/// An address of the build machinery: a builder's inbox (`builder-*`) or a build's reply
/// address (`r-*`), or log inbox (`logs-*`). No configured seat takes such a name.
pub fn is_build_address(seat: &Seat) -> bool {
    seat.as_str().starts_with("builder-")
        || seat.as_str().starts_with("r-")
        || seat.as_str().starts_with("logs-")
}

/// Durable handoff of one build (`HGL_STATE/moved.build.<id>` and fenced `run.<id>`).
/// A delivery at or below `through` belongs to an expired lane; its replacement carries
/// the same frozen job and a newer sequence, or `to == None` fences a terminal expiry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildMove {
    pub through: u64,
    pub job: BuildJob,
    pub to: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
}

impl BuildMove {
    pub fn owns_delivery(&self, job: &BuildJob, label: &str, seq: u64) -> bool {
        self.job == *job && self.owns_generation(label, seq)
    }

    pub fn owns_generation(&self, label: &str, seq: u64) -> bool {
        self.through < seq && self.to.as_deref() == Some(label)
    }

    pub fn owns_verdict(&self, v: &VerdictValue) -> bool {
        v.id.as_ref() == Some(&self.job.id)
            && self.job.head == v.head
            && self.job.base.as_ref() == Some(&v.main)
            && v.builder
                .as_deref()
                .zip(v.delivery)
                .is_some_and(|(label, seq)| self.owns_generation(label, seq))
    }
}

/// `moved.build.<id>` in `HGL_STATE`.
pub fn move_key(id: &str) -> String {
    format!("moved.build.{id}")
}

/// The build-note sequence is the delivery generation, independent of which host later
/// takes the same label. Expiry and recovery references each have their own distinct
/// recipient-specific `Nats-Msg-Id` so no cross-path collision can suppress another path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReceiptGeneration {
    Delivery(u64),
    Expired(u64),
    Recovery(u64),
}

impl ReceiptGeneration {
    pub fn message_id(self, to: &Seat) -> String {
        match self {
            Self::Delivery(seq) => format!("build-receipt-{seq}-{to}"),
            Self::Expired(seq) => format!("build-expired-{seq}-{to}"),
            Self::Recovery(seq) => format!("build-recovery-{seq}-{to}"),
        }
    }

    pub fn event_id(self) -> String {
        match self {
            Self::Delivery(seq) | Self::Recovery(seq) => format!("build-receipt-{seq}"),
            Self::Expired(seq) => format!("build-expired-{seq}"),
        }
    }

    pub fn from_message_id(id: &str, to: &Seat) -> Option<Self> {
        let (kind, rest) = id.strip_prefix("build-")?.split_once('-')?;
        let (seq, recipient) = rest.split_once('-')?;
        if recipient != to.as_str() {
            return None;
        }
        let seq = seq.parse().ok()?;
        match kind {
            "receipt" => Some(Self::Delivery(seq)),
            "expired" => Some(Self::Expired(seq)),
            "recovery" => Some(Self::Recovery(seq)),
            _ => None,
        }
    }

    pub fn sequence(self) -> u64 {
        match self {
            Self::Delivery(seq) | Self::Expired(seq) | Self::Recovery(seq) => seq,
        }
    }
}

/// Provenance binding a winning terminal `HGL_BUILD/run.<id>` CAS to builder-written
/// `HGL_BUILD/completion.<delivery>` evidence (hgl-ai#1323, #1383). Absent on historical
/// run rows, which remain historical and never establish an authenticated completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionProvenance {
    /// The winning `Kind::Build` delivery sequence (`completion.<delivery>`).
    pub delivery: u64,
    /// The KV revision of `HGL_BUILD/completion.<delivery>` committed before the run CAS.
    pub completion_rev: u64,
    /// Lowercase 64-hex SHA-256 digest of the exact `HGL_BUILD/completion.<delivery>` bytes.
    pub digest: String,
}

/// A `HGL_BUILD/run.<id>` record with optional completion provenance and handoff fence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(flatten)]
    pub summary: Summary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<CompletionProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<BuildMove>,
}

/// Builder-written durable completion evidence stored at `HGL_BUILD/completion.<delivery>`
/// before a terminal run CAS or before acknowledging a refusal that preserves a stopped run
/// (hgl-ai#1323, #1383).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCompletion {
    pub v: u32,
    /// The JetStream stream sequence of the `Kind::Build` delivery that produced this result.
    pub delivery: u64,
    /// The original frozen job envelope.
    pub job: BuildJob,
    /// The bounded terminal build summary.
    pub summary: Summary,
}

impl BuildCompletion {
    /// Validate internal consistency of builder completion evidence.
    pub fn check(&self) -> Result<(), String> {
        if self.v != BUILD_COMPLETION_VERSION {
            return Err(format!("completion version {}", self.v));
        }
        if self.delivery == 0 {
            return Err("completion delivery sequence must be positive".into());
        }
        check_build_id(&self.job.id).map_err(|e| e.to_string())?;
        super::check_head(&self.job.head).map_err(|e| e.to_string())?;
        check_repo(&self.job.repo).map_err(|e| e.to_string())?;
        if let Some(b) = &self.job.base {
            check_base(b).map_err(|e| e.to_string())?;
        }
        if reply_seat(&self.job.id).ok().as_ref() != Some(&self.job.reply_to) {
            return Err("completion job reply_to does not match build id".into());
        }
        if let Some(notify) = &self.job.notify
            && !may_receive_receipts(notify)
        {
            return Err("completion job notify seat may not receive receipts".into());
        }
        if self.job.worktree && (self.job.verdict.is_some() || self.job.full) {
            return Err("worktree completion carries no verdict".into());
        }
        if !self.summary.status.is_final() {
            return Err("completion summary is not terminal".into());
        }
        if builder_inbox(&self.summary.host).is_err() {
            return Err("completion summary host is not a valid builder label".into());
        }
        if self.summary.id != self.job.id
            || self.summary.repo != self.job.repo
            || self.summary.head.as_deref() != Some(self.job.head.as_str())
            || self.summary.base != self.job.base
            || self.summary.worktree != self.job.worktree
        {
            return Err("completion summary differs from its frozen job".into());
        }
        Ok(())
    }
}

/// Wire body of a coordinator build-recovery note on `hgl.notes.build-recovery.<recipient>`
/// (`Kind::Receipt`, sender `coord_seat`, hgl-ai#1323, #1383).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "recovery", rename_all = "kebab-case", deny_unknown_fields)]
pub enum BuildRecovery {
    /// Sleep grace expired with no replacement builder: terminal `NotRun` built from the
    /// committed `BuildMove` fence (`to == None`).
    Expired {
        v: u32,
        through: u64,
        from: String,
        job: BuildJob,
        summary: Summary,
    },
    /// Already final when the coordinator recovered: references builder-written
    /// `HGL_BUILD/completion.<delivery>` bound to the winning `run.<id>` CAS. Never carries
    /// an independently composed result.
    CompletionRef {
        v: u32,
        delivery: u64,
        run_rev: u64,
        completion_rev: u64,
        digest: String,
        host: String,
        job: BuildJob,
    },
}

impl BuildRecovery {
    /// Validate the structural envelope of a `hgl.notes.build-recovery.<recipient>` note.
    /// Hub-backed proof (`BuildMove` fence or `run.<id>` + `completion.<delivery>`) is
    /// checked by the receipt resolver.
    pub fn check(&self, note: &super::Note) -> Result<(), String> {
        if note.kind != super::Kind::Receipt {
            return Err(format!(
                "build-recovery notes must have kind receipt, not {}",
                note.kind
            ));
        }
        if note.recipient.is_broadcast() {
            return Err("build-recovery notes cannot be broadcast".into());
        }
        match self {
            Self::Expired {
                v,
                through,
                from,
                job,
                summary,
            } => {
                if *v != BUILD_RECOVERY_VERSION {
                    return Err(format!("build-recovery version {v}"));
                }
                if *through == 0 {
                    return Err("build-recovery expiry requires positive through sequence".into());
                }
                if builder_inbox(from).is_err() {
                    return Err("build-recovery expiry source is not a valid builder label".into());
                }
                job.check(note)?;
                if note.recipient != job.reply_to && job.notify.as_ref() != Some(&note.recipient) {
                    return Err("build-recovery recipient is neither reply_to nor notify".into());
                }
                if summary.status != BuildStatus::NotRun {
                    return Err(format!(
                        "build-recovery expiry may report only not-run, not {}",
                        summary.status
                    ));
                }
                if summary.id != job.id
                    || summary.repo != job.repo
                    || summary.head.as_deref() != Some(job.head.as_str())
                    || summary.base != job.base
                    || summary.worktree != job.worktree
                    || summary.host != *from
                {
                    return Err("build-recovery expiry summary differs from its frozen job".into());
                }
                Ok(())
            }
            Self::CompletionRef {
                v,
                delivery,
                run_rev,
                completion_rev,
                digest,
                host,
                job,
            } => {
                if *v != BUILD_RECOVERY_VERSION {
                    return Err(format!("build-recovery version {v}"));
                }
                if *delivery == 0 || *run_rev == 0 || *completion_rev == 0 {
                    return Err(
                        "build-recovery completion reference requires positive delivery and revisions"
                            .into(),
                    );
                }
                if !check_completion_digest(digest) {
                    return Err("invalid completion digest in build-recovery reference".into());
                }
                if builder_inbox(host).is_err() {
                    return Err("build-recovery host is not a valid builder label".into());
                }
                job.check(note)?;
                if note.recipient != job.reply_to && job.notify.as_ref() != Some(&note.recipient) {
                    return Err("build-recovery recipient is neither reply_to nor notify".into());
                }
                Ok(())
            }
        }
    }

    pub fn job(&self) -> &BuildJob {
        match self {
            Self::Expired { job, .. } | Self::CompletionRef { job, .. } => job,
        }
    }
}

/// Validate the JSON summary and envelope binding of a protected builder execution receipt
/// on `hgl.notes.builder.<recipient>` (`Kind::Receipt`, sender `builder-<label>`).
pub fn validate_protected_builder_receipt(note: &super::Note) -> Result<Summary, String> {
    if note.kind != super::Kind::Receipt {
        return Err(format!(
            "builder receipt must have kind receipt, not {}",
            note.kind
        ));
    }
    if !is_builder_inbox(&note.sender) {
        return Err(format!("sender {} is not a builder inbox", note.sender));
    }
    if note.recipient.is_broadcast() {
        return Err("builder receipts cannot be broadcast".into());
    }
    let repo = note
        .repo
        .as_deref()
        .ok_or_else(|| "builder receipt requires repo".to_string())?;
    check_repo(repo).map_err(|e| e.to_string())?;
    let head = note
        .head
        .as_deref()
        .ok_or_else(|| "builder receipt requires head".to_string())?;
    super::check_head(head).map_err(|e| e.to_string())?;
    if let Some(base) = note.base.as_deref() {
        check_base(base).map_err(|e| e.to_string())?;
    }
    let summary: Summary = serde_json::from_str(note.body.trim())
        .map_err(|_| "invalid build receipt summary".to_string())?;
    check_build_id(&summary.id).map_err(|e| e.to_string())?;
    if !summary.status.is_final() {
        return Err(format!(
            "builder receipt summary status {} is not terminal",
            summary.status
        ));
    }
    if builder_inbox(&summary.host).ok().as_ref() != Some(&note.sender) {
        return Err("builder receipt summary host does not match sender".into());
    }
    if summary.repo != repo || summary.head.as_deref() != Some(head) || summary.base != note.base {
        return Err("builder receipt summary differs from note envelope".into());
    }
    let reply_ok = reply_seat(&summary.id).ok().as_ref() == Some(&note.recipient);
    if !reply_ok && !may_receive_receipts(&note.recipient) {
        return Err(format!(
            "builder receipt recipient {} is neither r-{} nor a receipt seat",
            note.recipient, summary.id
        ));
    }
    Ok(summary)
}

/// Trust provenance of a resolved build receipt. Legacy ordinary receipts retain only
/// compatibility treatment and are never upgraded to protected-subject trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptTrust {
    /// Authenticated by `Role::Builder` on `hgl.notes.builder.<recipient>`.
    Builder,
    /// Authenticated by `Role::Coord` on `hgl.notes.build-recovery.<recipient>` backed by
    /// a committed `BuildMove` expiry fence (`to == None`).
    RecoveryExpired,
    /// Authenticated by `Role::Coord` on `hgl.notes.build-recovery.<recipient>` resolved
    /// against builder-written `HGL_BUILD/completion.<delivery>` and winning `run.<id>`.
    RecoveryCompletion,
    /// Legacy compatibility path on ordinary `hgl.notes.<recipient>` (unauthenticated).
    LegacyOrdinary,
}

impl ReceiptTrust {
    pub fn is_authenticated(self) -> bool {
        !matches!(self, Self::LegacyOrdinary)
    }
}

/// Logical completion identity used to deduplicate direct builder delivery
/// (`hgl.notes.builder.<to>`) and coordinator recovery-reference delivery
/// (`hgl.notes.build-recovery.<to>`) for the same build execution.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompletionDedupKey {
    pub build_id: String,
    pub delivery: u64,
    pub expired: bool,
}

/// A validated and resolved build receipt or recovery notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedReceipt {
    pub summary: Summary,
    pub trust: ReceiptTrust,
    pub dedup_key: Option<CompletionDedupKey>,
}

/// Result of validating a candidate build receipt or recovery notice against hub state.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptCheck {
    Valid(ResolvedReceipt),
    Invalid(String),
}

/// A seat a build receipt may go to (`notify`): a configured seat's name, not `all`,
/// `owner`, `console`, a builder or a reply address.
pub fn may_receive_receipts(seat: &Seat) -> bool {
    !seat.is_reserved() && !is_build_address(seat)
}

/// A repository name as recipes and checkouts use it: `[A-Za-z0-9_.-]`, not starting
/// with `.` (it names a key and a directory).
pub fn check_repo(repo: &str) -> Result<(), ProtoError> {
    let ok = !repo.is_empty()
        && repo.len() <= 100
        && !repo.starts_with('.')
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    if ok {
        Ok(())
    } else {
        Err(ProtoError::Unknown {
            what: "repository name",
            value: repo.to_string(),
        })
    }
}

/// A git branch or commit as a job's `base`: no option, space or path escape.
pub fn check_base(base: &str) -> Result<(), ProtoError> {
    let ok = !base.is_empty()
        && base.len() <= 200
        && !base.starts_with(['-', '/', '.'])
        && !base.contains("..")
        && !base.contains("//")
        && base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./-".contains(c));
    if ok {
        Ok(())
    } else {
        Err(ProtoError::Unknown {
            what: "base",
            value: base.to_string(),
        })
    }
}

/// The host-local source of a worktree build's commit object: an absolute path (`/dir` or
/// `C:/dir`) of at most [`MAX_WORKTREE_SOURCE`] bytes in `/`-separated plain components:
/// no `.` or `..`, no empty one, no control character and no backslash. An absolute path
/// cannot be read as a git option or a remote (`host:path`, `ext::`). The builder checks
/// the rest on its host (symlinks, kind).
pub fn check_worktree_source(source: &str) -> Result<(), ProtoError> {
    let rest = match source.as_bytes() {
        [b'/', ..] => &source[1..],
        [d, b':', b'/', ..] if d.is_ascii_alphabetic() => &source[3..],
        _ => "",
    };
    let ok = !rest.is_empty()
        && source.len() <= MAX_WORKTREE_SOURCE
        && !source.contains(|c: char| c.is_control() || c == '\\')
        && rest
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if ok {
        Ok(())
    } else {
        Err(ProtoError::Unknown {
            what: "worktree source",
            value: source
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect(),
        })
    }
}

impl BuildJob {
    /// The builder and coordinator rank landing gates, Ready gates, then
    /// ordinary work, preserving stream order within each class.
    pub fn queue_order(&self, seq: u64) -> (bool, bool, u64) {
        (self.verdict.is_none(), self.at_ready, seq)
    }

    /// The key this gate build's verdict goes in under recipe revision `recipe`: cold and
    /// full each select a distinct key beside the warm path-chosen one. `None` for a job
    /// that is no gate build.
    pub fn verdict_key(&self, recipe: u64) -> Option<String> {
        // A worktree build gives no verdict, whatever else it asks.
        if self.worktree || self.worktree_trigger.is_some() {
            return None;
        }
        let (name, base) = (self.verdict.as_deref()?, self.base.as_deref()?);
        let key = match (self.cold, self.full) {
            (false, false) => verdict_key,
            (false, true) => full_verdict_key,
            (true, false) => cold_verdict_key,
            (true, true) => cold_full_verdict_key,
        };
        Some(key(&self.repo, self.issue, name, &self.head, base, recipe))
    }

    /// A pinned full suite reports only to its protected reply address.
    pub fn is_full_suite(&self) -> bool {
        !self.worktree
            && matches!(
                self.worktree_trigger,
                Some(Trigger::Nightly | Trigger::ReleaseTag)
            )
    }

    pub fn is_release(&self) -> bool {
        !self.worktree && self.worktree_trigger == Some(Trigger::ReleaseTag)
    }

    /// A pull request's build with no base, no verdict, no named steps and no worktree
    /// (hgl-ai#2471). Nothing is compared, so path selection is unavailable and every step
    /// runs (a 23 minute run for a change in one directory).
    pub fn is_bare_pull_request(&self) -> bool {
        self.verdict.is_none()
            && !self.full
            && !self.measurement
            && self.base.is_none()
            && self.issue > 0
            && self.steps.is_none()
            && self.worktree_trigger.is_none()
            && !self.worktree
            && self.source.is_none()
    }

    /// Why a builder refuses this job from `sender`, which the caller says is a seat
    /// other than the controller's (`is_seat`): a seat's bare pull request build
    /// ([`BuildJob::is_bare_pull_request`]). The controller, an operator's host and the
    /// other jobs are no such sender. A seat asks `hgl-ai build gate`, whose answer has
    /// the base.
    pub fn refused_without_base(&self, sender: &Seat, is_seat: bool) -> Option<String> {
        (is_seat && self.is_bare_pull_request()).then(|| {
            format!(
                "refused: {sender} asked a build of {} #{} with no base, which would run every \
                 step; ask `hgl-ai build gate {} <PR>`, or name the steps",
                self.repo, self.issue, self.repo
            )
        })
    }

    /// Why this job, from the note `n`, cannot be run (it is then terminated): a version,
    /// id, head, repository or base of the wrong form, a disagreement with the note, a
    /// reply address other than its own, or a `notify` seat that may not get receipts.
    pub fn check(&self, n: &super::Note) -> Result<(), String> {
        let version = if self.worktree_trigger == Some(Trigger::Manual) {
            if self.verdict.is_some() || self.steps.as_ref().is_none_or(Vec::is_empty) {
                return Err("a manual build needs named steps and gives no verdict".into());
            }
            EXPLICIT_BUILD_VERSION
        } else if self.is_full_suite() {
            if self.issue != 0
                || self.base.is_some()
                || self.notify.is_some()
                || self.verdict.is_some()
                || self.steps.is_some()
                || self.recipe_rev.unwrap_or_default() == 0
            {
                return Err(
                    "a full suite needs a pinned recipe, every step and no PR or notify seat"
                        .into(),
                );
            }
            EXPLICIT_BUILD_VERSION
        } else if let Some(trigger) = &self.worktree_trigger {
            if !self.worktree
                || self.base.is_some()
                || matches!(
                    trigger,
                    Trigger::PullRequest { base: Some(_), .. }
                        | Trigger::PullRequest { full: true, .. }
                )
            {
                return Err("an explicit trigger needs a worktree snapshot without a base".into());
            }
            TRIGGER_BUILD_VERSION
        } else if self.worktree {
            WORKTREE_BUILD_VERSION
        } else if self.cold {
            COLD_BUILD_VERSION
        } else {
            BUILD_VERSION
        };
        let version = if self.measurement {
            if self.worktree || self.verdict.is_some() || self.is_full_suite() {
                return Err("a measurement needs an ordinary pushed build".into());
            }
            MEASUREMENT_BUILD_VERSION
        } else {
            version
        };
        if self.v != version {
            return Err(format!("job version {}", self.v));
        }
        check_build_id(&self.id).map_err(|e| e.to_string())?;
        super::check_head(&self.head).map_err(|e| e.to_string())?;
        check_repo(&self.repo).map_err(|e| e.to_string())?;
        if let Some(b) = &self.base {
            check_base(b).map_err(|e| e.to_string())?;
        }
        if n.repo.as_deref() != Some(self.repo.as_str())
            || n.head.as_deref() != Some(self.head.as_str())
            || n.base != self.base
            || n.issue != self.issue
        {
            return Err("the job's repo, head, base or issue differ from its note's".into());
        }
        if !self.train_base.is_empty()
            && (self.verdict.is_none()
                || !(2..=MAX_TRAIN_BASE).contains(&self.train_base.len())
                || self
                    .train_base
                    .iter()
                    .any(|sha| super::check_head(sha).is_err()))
        {
            return Err("invalid projected train base".into());
        }
        if self.worktree {
            if self.verdict.is_some() || self.full {
                return Err("a worktree build gives no verdict".into());
            }
            if !self.train_base.is_empty() {
                return Err("a worktree build has no projected train base".into());
            }
            let source = self.source.as_deref().unwrap_or_default();
            check_worktree_source(source).map_err(|e| e.to_string())?;
        } else if self.source.is_some() {
            return Err("source: only a worktree build reads one".into());
        }
        if self.full && self.verdict.is_none() {
            return Err("full: only a gate build gives a full verdict".into());
        }
        if self.at_ready && self.verdict.is_none() {
            return Err("at_ready: only a gate build is asked at Ready".into());
        }
        if let Some(v) = &self.verdict {
            if self.issue == 0 || self.base.is_none() {
                return Err(format!(
                    "verdict {v}: a gate build needs a pull request and a base"
                ));
            }
            if self.recipe_rev.is_some() {
                return Err(format!(
                    "verdict {v}: a gate build runs the current recipe, not revision {}",
                    self.recipe_rev.unwrap_or_default()
                ));
            }
            if self.steps.is_some() {
                return Err(format!(
                    "verdict {v}: a gate build runs every step selected by the recipe"
                ));
            }
            if verdict_platform(v).is_none() {
                return Err(format!(
                    "verdict {v}: not a platform's name (linux, macos or mac, windows)"
                ));
            }
            // The base is the `main` commit the verdict binds, not a branch that moves.
            let base = self.base.as_deref().unwrap_or_default();
            super::check_head(base).map_err(|e| format!("verdict {v}: base {e}"))?;
            super::check_state_key(&self.verdict_key(0).unwrap_or_default())
                .map_err(|e| e.to_string())?;
        }
        if reply_seat(&self.id).ok().as_ref() != Some(&self.reply_to) {
            return Err(format!(
                "reply_to {} is not the build's own address r-{}",
                self.reply_to, self.id
            ));
        }
        if let Some(s) = &self.notify
            && !may_receive_receipts(s)
        {
            return Err(format!(
                "notify {s}: not a seat that may get build receipts"
            ));
        }
        Ok(())
    }
}

/// `HGL_VERDICTS/verdict.<repo>.<pr>.<name>.<pair>`: the local build verdict `name` of pull
/// request `pr` for `head` merged onto `main` under recipe revision `recipe`
/// (docs/protocol.md §8). `<pair>` is 24 hex digits of SHA-256 over the three: each key
/// holds what one build judges, so no build for another head, `main` or recipe can
/// displace it, and the gate reads only the key of what it needs.
pub fn verdict_key(repo: &str, pr: u64, name: &str, head: &str, main: &str, recipe: u64) -> String {
    pair_key(repo, pr, name, &format!("{head} {main} r{recipe}"))
}

/// The key of a full verdict (hgl-ai#1073): as [`verdict_key`], with `<pair>` taken over
/// `<head> <main> r<recipe> full`. A path-chosen verdict of the same trio never sits in it,
/// and a full one never displaces the gate's.
pub fn full_verdict_key(
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
    recipe: u64,
) -> String {
    pair_key(repo, pr, name, &format!("{head} {main} r{recipe} full"))
}

/// The key of a cold verdict (hgl-ai#1066), beside the warm verdict of the same exact
/// head, main and recipe. A cold result never displaces the gate's warm result.
pub fn cold_verdict_key(
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
    recipe: u64,
) -> String {
    pair_key(repo, pr, name, &format!("{head} {main} r{recipe} cold"))
}

/// The key of a cold full verdict, distinct from all three other verdict scopes.
pub fn cold_full_verdict_key(
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
    recipe: u64,
) -> String {
    pair_key(
        repo,
        pr,
        name,
        &format!("{head} {main} r{recipe} cold full"),
    )
}

fn pair_key(repo: &str, pr: u64, name: &str, pair: &str) -> String {
    let mut h = Sha256::new();
    h.update(pair.as_bytes());
    format!(
        "{}{name}.{}",
        verdict_prefix(repo, pr),
        &hex::encode(h.finalize())[..24]
    )
}

/// The prefix of every verdict key of pull request `pr`: `verdict.<repo>.<pr>.`.
pub fn verdict_prefix(repo: &str, pr: u64) -> String {
    format!("verdict.{repo}.{pr}.")
}

/// Prefix of the durable train requests for a pull request, one slot per verdict name.
pub fn train_build_prefix(repo: &str, pr: u64) -> String {
    format!("{TRAIN_BUILD_PREFIX}{repo}.{pr}.")
}

/// The platform a verdict name stands for: a platform's name, or `mac` for macOS.
pub fn verdict_platform(name: &str) -> Option<Platform> {
    match name {
        "mac" => Some(Platform::Macos),
        n => n.parse().ok(),
    }
}

/// What a verdict says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictWord {
    Pass,
    Fail,
    /// The build did not judge the code: a missing prerequisite, a head that does not
    /// merge onto `main`.
    NotRun,
    /// A builder is building it.
    Running,
}

impl VerdictWord {
    pub fn as_str(self) -> &'static str {
        match self {
            VerdictWord::Pass => "pass",
            VerdictWord::Fail => "fail",
            VerdictWord::NotRun => "not-run",
            VerdictWord::Running => "running",
        }
    }
    fn parse(s: &str) -> Option<VerdictWord> {
        [
            VerdictWord::Pass,
            VerdictWord::Fail,
            VerdictWord::NotRun,
            VerdictWord::Running,
        ]
        .into_iter()
        .find(|w| w.as_str() == s)
    }
    /// The word of a build that ended so.
    pub fn of(status: BuildStatus) -> VerdictWord {
        match status {
            BuildStatus::Pass => VerdictWord::Pass,
            BuildStatus::Fail => VerdictWord::Fail,
            BuildStatus::Queued | BuildStatus::Running | BuildStatus::Paused => {
                VerdictWord::Running
            }
            BuildStatus::NotRun | BuildStatus::Stopped => VerdictWord::NotRun,
        }
    }
}

/// A verdict value: `<head> <main> <word> [<build id> <builder> r<recipe-or-dash>[@<delivery>] [until=<UTC>|tree=<id>]
/// [scope=full] [scope=release] [base-tree=<id>] [<reason>]]`. `main` is the commit the head was merged onto, `-` where the build stopped
/// before it knew one. The recipe revision is `-` if unknown. The optional delivery is the
/// JetStream sequence of the build request. On a `running` verdict, `until` gives the
/// deadline after which the gate presumes the builder is gone. Only `pass` and `fail` for
/// this head on this `main` decide the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerdictValue {
    pub head: String,
    pub main: String,
    pub word: VerdictWord,
    pub id: Option<String>,
    pub builder: Option<String>,
    pub recipe: Option<u64>,
    pub delivery: Option<u64>,
    /// `YYYYMMDDTHHMMSSZ`: the bound of a `running` value.
    pub until: Option<String>,
    /// Root tree of the prepared checkout on a judged verdict, when recorded.
    pub tree: Option<String>,
    /// `scope=full` on a judged verdict: every step of the recipe ran, none left out by
    /// path (hgl-ai#1073).
    pub full: bool,
    /// `scope=release` on a judged verdict: the builder ran the recipe's `[release]` steps
    /// for this platform and every one passed (hgl-ai#2441). Only the builder writes it.
    pub release: bool,
    /// Root tree of `main` on a judged verdict, when recorded (hgl-ai#2932). It follows the
    /// scopes, so a reader that predates it still reads them and takes it for the reason.
    pub base_tree: Option<String>,
    pub reason: Option<String>,
}

impl VerdictValue {
    /// The value a build's summary gives, if it is the build of `head` merged onto a base.
    pub fn of(s: &Summary) -> Option<VerdictValue> {
        let head = s.head.clone()?;
        let mut word = VerdictWord::of(s.status);
        // A narrowed build judged only some tests: it decides no gate (hgl-ai#1698).
        if s.narrowed() && word != VerdictWord::Running {
            word = VerdictWord::NotRun;
        }
        // A judged build always knows the main it judged.
        let main = match (&s.base_sha, word) {
            (Some(m), _) => m.clone(),
            (None, VerdictWord::NotRun) => "-".into(),
            (None, _) => return None,
        };
        let reason = match word {
            VerdictWord::Pass => {
                let skipped: Vec<_> = s
                    .steps
                    .iter()
                    .filter(|step| step.status == StepStatus::Skipped)
                    .map(|step| step.name.as_str())
                    .collect();
                (!skipped.is_empty()).then(|| format!("skipped: {}", skipped.join(", ")))
            }
            VerdictWord::NotRun if s.narrowed() => {
                Some("an iteration build that chose its tests by changed path".into())
            }
            VerdictWord::NotRun => s.not_run_reason(),
            VerdictWord::Fail => s
                .steps
                .iter()
                .find(|x| x.status == StepStatus::Fail)
                .map(|x| format!("step {} failed", x.name)),
            VerdictWord::Running => None,
        };
        // Two names per list (40 characters each) leave room under 300 for
        // the decisive failure. List a failed retry before stopped retries.
        let mut details = Vec::new();
        for (label, flaky) in [("flaky", true), ("retried", false)] {
            let mut steps: Vec<_> = s
                .steps
                .iter()
                .filter(|step| step.first_attempt.is_some() && step.flaky == flaky)
                .collect();
            if !steps.is_empty() {
                steps.sort_by_key(|step| step.status != StepStatus::Fail);
                let names: Vec<_> = steps
                    .iter()
                    .take(2)
                    .map(|step| step.name.as_str())
                    .collect();
                let mut list = format!("{label}: {}", names.join(", "));
                if steps.len() > names.len() {
                    list.push_str(&format!(" (+{} more)", steps.len() - names.len()));
                }
                details.push(list);
            }
        }
        details.extend(reason);
        let reason = (!details.is_empty()).then(|| details.join(", "));
        Some(VerdictValue {
            head,
            main,
            word,
            id: Some(s.id.clone()),
            builder: Some(s.host.clone()),
            recipe: s.recipe_rev,
            delivery: None,
            until: None,
            tree: match word {
                VerdictWord::Pass | VerdictWord::Fail => s.tree.clone(),
                _ => None,
            },
            full: false,
            release: false,
            base_tree: match word {
                VerdictWord::Pass | VerdictWord::Fail => s.base_tree.clone(),
                _ => None,
            },
            reason,
        })
    }

    pub fn render(&self) -> String {
        let mut v = format!("{} {} {}", self.head, self.main, self.word.as_str());
        if let Some(id) = &self.id {
            v.push_str(&format!(" {id} {}", self.builder.as_deref().unwrap_or("-")));
            match self.recipe {
                Some(r) => v.push_str(&format!(" r{r}")),
                None => v.push_str(" r-"),
            }
            if let Some(seq) = self.delivery {
                v.push_str(&format!("@{seq}"));
            }
            if let Some(u) = &self.until {
                v.push_str(&format!(" until={u}"));
            }
            if self.judged()
                && let Some(tree) = &self.tree
                && super::check_head(tree).is_ok()
            {
                v.push_str(&format!(" tree={tree}"));
            }
            if self.judged() && self.full {
                v.push_str(" scope=full");
            }
            if self.judged() && self.release {
                v.push_str(" scope=release");
            }
            if self.judged()
                && let Some(tree) = &self.base_tree
                && super::check_head(tree).is_ok()
            {
                v.push_str(&format!(" base-tree={tree}"));
            }
            if let Some(r) = self.reason.as_deref().and_then(bounded_verdict_reason) {
                v.push_str(&format!(" {r}"));
            }
        }
        v
    }

    pub fn parse(value: &str) -> Option<VerdictValue> {
        let mut w = value.trim().splitn(6, char::is_whitespace);
        let head = w.next()?.to_string();
        let main = w.next()?.to_string();
        let word = VerdictWord::parse(w.next()?)?;
        let id = w.next().map(String::from);
        let builder = w.next().map(String::from);
        let mut rest = w.next().unwrap_or_default().trim();
        let mut recipe = None;
        let mut delivery = None;
        if let Some((tok, more)) = split_word(rest)
            && let Some(r) = tok.strip_prefix('r')
        {
            let (revision, seq) = r
                .split_once('@')
                .map_or((r, None), |(r, seq)| (r, Some(seq)));
            if revision == "-" || revision.parse::<u64>().is_ok() {
                recipe = revision.parse().ok();
                delivery = seq.map(str::parse).transpose().ok()?;
                rest = more;
            }
        }
        let mut until = None;
        if let Some((tok, more)) = split_word(rest)
            && let Some(u) = tok.strip_prefix("until=")
        {
            until = Some(u.to_string());
            rest = more;
        }
        let mut tree = None;
        if matches!(word, VerdictWord::Pass | VerdictWord::Fail)
            && let Some((tok, more)) = split_word(rest)
            && let Some(id) = tok.strip_prefix("tree=")
            && super::check_head(id).is_ok()
        {
            tree = Some(id.to_owned());
            rest = more;
        }
        let mut full = false;
        if matches!(word, VerdictWord::Pass | VerdictWord::Fail)
            && let Some((tok, more)) = split_word(rest)
            && tok == "scope=full"
        {
            full = true;
            rest = more;
        }
        let mut release = false;
        if matches!(word, VerdictWord::Pass | VerdictWord::Fail)
            && let Some((tok, more)) = split_word(rest)
            && tok == "scope=release"
        {
            release = true;
            rest = more;
        }
        let mut base_tree = None;
        if matches!(word, VerdictWord::Pass | VerdictWord::Fail)
            && let Some((tok, more)) = split_word(rest)
            && let Some(id) = tok.strip_prefix("base-tree=")
            && super::check_head(id).is_ok()
        {
            base_tree = Some(id.to_owned());
            rest = more;
        }
        let reason = Some(rest.trim().to_string()).filter(|r| !r.is_empty());
        Some(VerdictValue {
            head,
            main,
            word,
            id,
            builder,
            recipe,
            delivery,
            until,
            tree,
            full,
            release,
            base_tree,
            reason,
        })
    }

    /// Keep only a pending build hint, so another gate can follow this build's id: the
    /// value of a displaced writer judges nothing.
    pub fn demote(&mut self) {
        self.word = VerdictWord::Running;
        self.builder = None;
        self.delivery = None;
        self.tree = None;
        self.full = false;
        self.release = false;
        self.base_tree = None;
        self.until = None;
        self.reason = None;
    }

    /// For this head merged onto this main.
    pub fn is_for(&self, head: &str, main: &str) -> bool {
        self.head == head && self.main == main
    }

    /// `pass` or `fail`: final in its key.
    pub fn judged(&self) -> bool {
        matches!(self.word, VerdictWord::Pass | VerdictWord::Fail)
    }

    /// A `running` value past its bound at `now` (`YYYYMMDDTHHMMSSZ`): its builder is
    /// presumed gone.
    pub fn expired(&self, now: &str) -> bool {
        self.word == VerdictWord::Running && self.until.as_deref().is_some_and(|u| u < now)
    }
}

/// Verdict reasons are a bounded single line for storage and terminal output.
fn bounded_verdict_reason(reason: &str) -> Option<String> {
    let mut line: String = reason
        .split_whitespace()
        .flat_map(|word| {
            word.chars()
                .filter(|c| !c.is_control())
                .chain(std::iter::once(' '))
        })
        .take(300)
        .collect();
    line.truncate(line.trim_end().len());
    (!line.is_empty()).then_some(line)
}

/// The first word of `s` and the rest.
fn split_word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    Some(match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    })
}

/// The inbox of the builder `label`: `builder-<label>`.
pub fn builder_inbox(label: &str) -> Result<Seat, ProtoError> {
    Seat::new(format!("builder-{label}"))
}

/// Where the receipt of build `id` goes: `r-<id>`, an address no seat serves, so the
/// requester reads it from the stream.
pub fn reply_seat(id: &str) -> Result<Seat, ProtoError> {
    Seat::new(format!("r-{id}"))
}

/// A build id: `YYYYMMDD-HHMMSS-xxxxxx` (UTC, then 6 hex digits), ordered by start.
pub fn new_build_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = chrono::Utc::now();
    let mut h = Sha256::new();
    h.update(now.timestamp_nanos_opt().unwrap_or_default().to_be_bytes());
    h.update(std::process::id().to_be_bytes());
    h.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    h.update(format!("{:?}", std::thread::current().id()).as_bytes());
    format!(
        "{}-{}",
        now.format("%Y%m%d-%H%M%S"),
        &hex::encode(h.finalize())[..6]
    )
}

/// Check a build id's form (it becomes a key, a directory and an address).
pub fn check_build_id(id: &str) -> Result<(), ProtoError> {
    let b = id.as_bytes();
    let ok = b.len() == 22
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 15 => *c == b'-',
            0..=14 => c.is_ascii_digit(),
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        });
    if ok {
        Ok(())
    } else {
        Err(ProtoError::Unknown {
            what: "build id",
            value: id.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        let a = new_build_id();
        let b = new_build_id();
        assert_ne!(a, b);
        check_build_id(&a).unwrap();
        assert!(check_build_id("20261127-083000-ABCDEF").is_err());
        assert!(check_build_id("x").is_err());
        assert!(check_build_id("20261127-083000-abc").is_err());
        assert_eq!(reply_seat(&a).unwrap().as_str().len(), 24);
        assert_eq!(builder_inbox("lab1").unwrap().as_str(), "builder-lab1");
        assert!(builder_inbox(&"x".repeat(25)).is_err());
        assert_eq!(run_key(&a), format!("run.{a}"));
        assert_eq!(recipe_key("hgl_spec"), "recipe.hgl_spec");
        assert_eq!(builder_key("lab1"), "builder.lab1");
    }

    #[test]
    fn job_checks() {
        let id = new_build_id();
        let head = "8a5c3d264c2edbbdaa61530d810bff276c3eebba";
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: id.clone(),
            repo: "demo".into(),
            head: head.into(),
            base: Some("main".into()),
            issue: 0,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: reply_seat(&id).unwrap(),
            notify: Some(Seat::new("w1").unwrap()),
            requester: "w1".into(),
        };
        let mut n = crate::Note::new(
            Seat::new("w1").unwrap(),
            builder_inbox("lab1").unwrap(),
            crate::Kind::Build,
            "{}",
        );
        n.repo = Some("demo".into());
        n.head = Some(head.into());
        n.base = Some("main".into());
        job.check(&n).unwrap();
        let mut measured = job.clone();
        measured.measurement = true;
        assert!(measured.check(&n).is_err());
        measured.v = MEASUREMENT_BUILD_VERSION;
        measured.check(&n).unwrap();
        // Stripping an unknown field in transit cannot produce an ordinary job.
        measured.measurement = false;
        assert!(measured.check(&n).is_err());
        let bad = |f: &dyn Fn(&mut BuildJob)| {
            let mut j = job.clone();
            f(&mut j);
            j.check(&n).unwrap_err()
        };
        assert!(bad(&|j| j.id = "../x".into()).contains("build id"));
        assert!(bad(&|j| j.repo = "../demo".into()).contains("repository"));
        assert!(bad(&|j| j.base = Some("--upload-pack=x".into())).contains("base"));
        assert!(bad(&|j| j.reply_to = Seat::owner()).contains("reply_to"));
        assert!(bad(&|j| j.notify = Some(Seat::broadcast())).contains("notify"));
        assert!(bad(&|j| j.notify = Some(Seat::new("r-x").unwrap())).contains("notify"));
        assert!(bad(&|j| j.head = "b".repeat(40)).contains("differ"));
        // A full verdict is a gate build's (hgl-ai#1073).
        assert!(bad(&|j| j.full = true).contains("only a gate build"));
        // A gate build: a pull request, a base, every step, a platform's name.
        let mut gate = job.clone();
        gate.issue = 7;
        gate.base = Some("0a".repeat(20));
        gate.verdict = Some("mac".into());
        n.issue = 7;
        n.base = gate.base.clone();
        gate.check(&n).unwrap();
        let bad_gate = |f: &dyn Fn(&mut BuildJob)| {
            let mut j = gate.clone();
            f(&mut j);
            j.check(&n).unwrap_err()
        };
        assert!(bad_gate(&|j| j.verdict = Some("freebsd".into())).contains("platform"));
        assert!(bad_gate(&|j| j.steps = Some(vec!["test".into()])).contains("every step"));
        assert!(bad_gate(&|j| j.recipe_rev = Some(3)).contains("current recipe"));
        // A full gate build's verdict goes in its own key.
        let mut full = gate.clone();
        full.full = true;
        full.check(&n).unwrap();
        let main = gate.base.clone().unwrap();
        assert_eq!(
            gate.verdict_key(4),
            Some(verdict_key("demo", 7, "mac", head, &main, 4))
        );
        assert_eq!(
            full.verdict_key(4),
            Some(full_verdict_key("demo", 7, "mac", head, &main, 4))
        );
        assert_eq!(job.verdict_key(4), None);
        // A cold job has a version an older builder refuses and a verdict key of its own.
        let mut cold = gate.clone();
        cold.cold = true;
        cold.v = COLD_BUILD_VERSION;
        cold.check(&n).unwrap();
        assert_eq!(
            cold.verdict_key(4),
            Some(cold_verdict_key("demo", 7, "mac", head, &main, 4))
        );
        let cold_full = BuildJob {
            full: true,
            ..cold.clone()
        };
        assert_eq!(
            cold_full.verdict_key(4),
            Some(cold_full_verdict_key("demo", 7, "mac", head, &main, 4))
        );
        for other in [gate.verdict_key(4).unwrap(), full.verdict_key(4).unwrap()] {
            assert_ne!(cold.verdict_key(4).unwrap(), other);
            assert_ne!(cold_full.verdict_key(4).unwrap(), other);
        }
        let cold_wire = serde_json::to_string(&cold).unwrap();
        assert!(cold_wire.contains("\"cold\":true"), "{cold_wire}");
        assert_eq!(serde_json::from_str::<BuildJob>(&cold_wire).unwrap(), cold);
        let mut wrong_version = cold.clone();
        wrong_version.v = BUILD_VERSION;
        assert!(wrong_version.check(&n).unwrap_err().contains("version"));
        let mut warm_v2 = gate.clone();
        warm_v2.v = COLD_BUILD_VERSION;
        assert!(warm_v2.check(&n).unwrap_err().contains("version"));
        let wire = serde_json::to_string(&full).unwrap();
        assert!(wire.contains("\"full\":true"), "{wire}");
        assert_eq!(serde_json::from_str::<BuildJob>(&wire).unwrap(), full);
        assert!(!serde_json::to_string(&gate).unwrap().contains("full"));
        // Accept older gate envelopes. The driver enforces fail-fast.
        let mut going = gate.clone();
        going.keep_going = true;
        going.check(&n).unwrap();
        // The base is a commit, never a branch that moves under the verdict.
        let mut branch = gate.clone();
        branch.base = Some("main".into());
        let mut nb = n.clone();
        nb.base = branch.base.clone();
        assert!(branch.check(&nb).unwrap_err().contains("base"));
        let mut no_pr = gate.clone();
        no_pr.issue = 0;
        n.issue = 0;
        assert!(no_pr.check(&n).unwrap_err().contains("pull request"));
        assert!(is_build_address(&Seat::new("builder-lab1").unwrap()));
        assert!(is_build_address(&Seat::new("logs-lab1").unwrap()));
        assert!(!may_receive_receipts(&Seat::new("logs-lab1").unwrap()));
        assert!(!may_receive_receipts(&Seat::console()));
    }

    #[test]
    fn remote_release_jobs_require_full_pinned_non_pr_requests() {
        let mut job = sample_job("20261213-080000-000001", None);
        job.issue = 0;
        job.base = None;
        job.v = RELEASE_BUILD_VERSION;
        job.worktree_trigger = Some(Trigger::ReleaseTag);
        let mut note = crate::Note::new(
            Seat::new("coord").unwrap(),
            builder_inbox("lab1").unwrap(),
            crate::Kind::Build,
            "{}",
        );
        note.repo = Some(job.repo.clone());
        note.head = Some(job.head.clone());
        job.check(&note).unwrap();
        let reject = |edit: fn(&mut BuildJob)| {
            let mut bad = job.clone();
            edit(&mut bad);
            let mut envelope = note.clone();
            envelope.issue = bad.issue;
            envelope.base.clone_from(&bad.base);
            assert!(bad.check(&envelope).is_err());
        };
        reject(|j| j.v = BUILD_VERSION);
        reject(|j| j.steps = Some(vec!["test".into()]));
        reject(|j| j.issue = 42);
        reject(|j| j.base = Some("main".into()));
        reject(|j| j.verdict = Some("linux".into()));
        reject(|j| j.recipe_rev = None);
    }

    /// hgl-ai#1321: a worktree job has a version of its own, a host-local source, and never
    /// a verdict; an older builder and a job of another form refuse what they cannot honour.
    #[test]
    fn worktree_job_checks() {
        let id = new_build_id();
        let head = "8a5c3d264c2edbbdaa61530d810bff276c3eebba";
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: WORKTREE_BUILD_VERSION,
            id: id.clone(),
            repo: "demo".into(),
            head: head.into(),
            base: None,
            issue: 7,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: true,
            source: Some("/work/w1/snapshot.bundle".into()),
            verdict: None,
            full: false,
            reply_to: reply_seat(&id).unwrap(),
            notify: None,
            requester: "w1".into(),
        };
        let mut n = crate::Note::new(
            Seat::new("w1").unwrap(),
            builder_inbox("lab1").unwrap(),
            crate::Kind::Build,
            "{}",
        );
        n.repo = Some("demo".into());
        n.head = Some(head.into());
        n.issue = 7;
        job.check(&n).unwrap();
        let bad = |f: &dyn Fn(&mut BuildJob)| {
            let mut j = job.clone();
            f(&mut j);
            j.check(&n).unwrap_err()
        };
        let mut foreground = job.clone();
        foreground.worktree_trigger = Some(Trigger::Full);
        assert!(foreground.check(&n).is_err());
        foreground.v = TRIGGER_BUILD_VERSION;
        foreground.check(&n).unwrap();
        foreground.worktree = false;
        foreground.source = None;
        assert!(foreground.check(&n).is_err());
        // Never a verdict, in any form: the combination is refused, not narrowed.
        assert!(bad(&|j| j.full = true).contains("no verdict"));
        let mut gate = job.clone();
        gate.verdict = Some("mac".into());
        gate.base = Some("0a".repeat(20));
        let mut gate_note = n.clone();
        gate_note.base = gate.base.clone();
        assert!(gate.check(&gate_note).unwrap_err().contains("no verdict"));
        assert!(bad(&|j| j.verdict = Some("linux".into())).contains("no verdict"));
        assert!(bad(&|j| j.train_base = vec![head.into(); 2]).contains("train"));
        // An older builder's versions refuse it; a newer one's job does not pass as older.
        for v in [BUILD_VERSION, COLD_BUILD_VERSION] {
            assert!(bad(&|j| j.v = v).contains("version"));
        }
        let mut cold = job.clone();
        cold.cold = true;
        cold.check(&n).unwrap();
        let mut warm_v3 = job.clone();
        warm_v3.worktree = false;
        warm_v3.source = None;
        assert!(warm_v3.check(&n).unwrap_err().contains("version"));
        // The source is required, plain and absolute; only a worktree job has one.
        assert!(bad(&|j| j.source = None).contains("worktree source"));
        assert!(bad(&|j| j.source = Some("snapshot.bundle".into())).contains("worktree source"));
        let mut plain = job.clone();
        plain.v = BUILD_VERSION;
        plain.worktree = false;
        assert!(plain.check(&n).unwrap_err().contains("only a worktree"));
        // It never yields a verdict key, whatever it is built from.
        let mut named = job.clone();
        named.verdict = Some("mac".into());
        named.base = Some("0a".repeat(20));
        assert_eq!(named.verdict_key(4), None);
        // On the wire the flag and the source stay with the job; a plain job has neither.
        let wire = serde_json::to_string(&job).unwrap();
        assert!(wire.contains("\"worktree\":true"), "{wire}");
        assert_eq!(serde_json::from_str::<BuildJob>(&wire).unwrap(), job);
        plain.source = None;
        let plain_wire = serde_json::to_string(&plain).unwrap();
        assert!(
            !plain_wire.contains("worktree") && !plain_wire.contains("source"),
            "{plain_wire}"
        );
    }

    #[test]
    fn worktree_sources() {
        for ok in [
            "/work/w1/src/.git",
            "/home/a b/snap.bundle",
            "C:/work/snap.bundle",
            "/x",
        ] {
            check_worktree_source(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        let long = format!("/{}", "a".repeat(MAX_WORKTREE_SOURCE));
        for bad in [
            "",
            "/",
            "C:/",
            "relative/path",
            "./x",
            "-x",
            "--upload-pack=sh",
            "/a/../b",
            "/a/./b",
            "/a//b",
            "/a/",
            "/a/..",
            "host:/x",
            "ext::sh -c id",
            "file:///x",
            "https://example.invalid/x",
            "/a\\b",
            "/a\nb",
            "/a\0b",
            "\\\\server\\share",
            long.as_str(),
        ] {
            assert!(check_worktree_source(bad).is_err(), "{bad:?}");
        }
        // An error shows no control character of what it refuses.
        let e = check_worktree_source("/a\u{1b}[31m\nb/../c")
            .unwrap_err()
            .to_string();
        assert!(!e.contains(char::is_control), "{e:?}");
    }

    #[test]
    fn queue_time_covers_the_last_jobs() {
        assert_eq!(QueueTime::of(&[]), None);
        assert_eq!(
            QueueTime::of(&[3000, 1000, 2000]),
            Some(QueueTime {
                jobs: 3,
                last_ms: 2000,
                mean_ms: 2000,
                max_ms: 3000
            })
        );
        // Only the last QUEUE_WINDOW count: the old, long wait is out of the window.
        let mut waits = vec![900_000];
        waits.extend(std::iter::repeat_n(10, QUEUE_WINDOW));
        let q = QueueTime::of(&waits).unwrap();
        assert_eq!(
            q,
            QueueTime {
                jobs: QUEUE_WINDOW as u32,
                last_ms: 10,
                mean_ms: 10,
                max_ms: 10
            }
        );
        // The mean does not overflow on the largest waits.
        let q = QueueTime::of(&[u64::MAX, u64::MAX]).unwrap();
        assert_eq!((q.mean_ms, q.max_ms), (u64::MAX, u64::MAX));
    }

    #[test]
    fn many_flaky_steps_leave_room_for_the_failed_retry() {
        let job = sample_job("20261127-083000-3fa9c1", None);
        let mut s = sample_summary(&job, "lab1", BuildStatus::Fail);
        s.base_sha = Some("b".repeat(40));
        for n in 0..9 {
            let status = if n < 8 {
                StepStatus::Pass
            } else {
                StepStatus::Fail
            };
            let mut step = StepSummary::new(format!("{n:040}"), status);
            step.flaky = n < 8;
            step.first_attempt = Some(Box::new(FailedAttempt {
                exit: Some(1),
                reason: None,
                wall_ms: 1,
                log_bytes: 0,
                errors: 0,
                warnings: 0,
                artifacts: vec![],
            }));
            s.steps.push(step);
        }
        let line = VerdictValue::of(&s).unwrap().render();
        assert!(line.contains("(+6 more)"), "{line}");
        assert!(
            line.ends_with(&format!("retried: {0:040}, step {0:040} failed", 8)),
            "{line}"
        );
    }

    #[test]
    fn verdict_values() {
        let (h, m) = ("h".repeat(40), "m".repeat(40));
        // One key per head, main and recipe revision, under the pull request's prefix.
        let k = verdict_key("hgl-compiler", 1037, "mac", &h, &m, 4);
        assert!(k.starts_with("verdict.hgl-compiler.1037.mac."), "{k}");
        assert_eq!(k.len(), "verdict.hgl-compiler.1037.mac.".len() + 24);
        crate::check_state_key(&verdict_key("homebrew-hgraph", 99999, "windows", &h, &m, 9))
            .unwrap();
        assert_eq!(k, verdict_key("hgl-compiler", 1037, "mac", &h, &m, 4));
        for other in [
            verdict_key("hgl-compiler", 1037, "mac", &m, &m, 4),
            verdict_key("hgl-compiler", 1037, "mac", &h, &h, 4),
            verdict_key("hgl-compiler", 1037, "mac", &h, &m, 5),
            verdict_key("hgl-compiler", 1037, "linux", &h, &m, 4),
        ] {
            assert_ne!(k, other);
        }
        assert!(k.starts_with(&verdict_prefix("hgl-compiler", 1037)));
        assert_eq!(verdict_platform("mac"), Some(Platform::Macos));
        assert_eq!(verdict_platform("macos"), Some(Platform::Macos));
        assert_eq!(verdict_platform("linux"), Some(Platform::Linux));
        assert_eq!(verdict_platform("arm"), None);
        // The form the gate has always read.
        let v = VerdictValue::parse(&format!("{h} {m} pass")).unwrap();
        assert_eq!(v.word, VerdictWord::Pass);
        assert!(v.is_for(&h, &m) && !v.is_for(&h, &h));
        assert_eq!(v.render(), format!("{h} {m} pass"));
        let v = VerdictValue {
            head: h.clone(),
            main: "-".into(),
            word: VerdictWord::NotRun,
            id: Some("20261127-083000-3fa9c1".into()),
            builder: Some("lab1".into()),
            recipe: Some(4),
            delivery: None,
            until: None,
            tree: None,
            full: false,
            release: false,
            base_tree: None,
            reason: Some("head does not\nmerge onto main".into()),
        };
        let text = v.render();
        assert_eq!(
            text,
            format!("{h} - not-run 20261127-083000-3fa9c1 lab1 r4 head does not merge onto main")
        );
        assert_eq!(VerdictValue::parse(&text).unwrap().recipe, Some(4));
        let noisy = VerdictValue {
            reason: Some(format!("needs\ntool:na\u{1b}me {}", "x".repeat(500))),
            ..v.clone()
        };
        let reason = VerdictValue::parse(&noisy.render())
            .unwrap()
            .reason
            .unwrap();
        assert!(reason.starts_with("needs tool:name "));
        assert_eq!(reason.chars().count(), 300);
        assert!(!reason.chars().any(char::is_control));
        // A running value is bounded.
        let run = VerdictValue {
            word: VerdictWord::Running,
            main: m.clone(),
            recipe: None,
            until: Some("20261127T090000Z".into()),
            reason: None,
            ..v.clone()
        };
        let t = run.render();
        assert_eq!(
            t,
            format!("{h} {m} running 20261127-083000-3fa9c1 lab1 r- until=20261127T090000Z")
        );
        let back = VerdictValue::parse(&t).unwrap();
        assert_eq!(back, run);
        let tagged = VerdictValue {
            delivery: Some(17),
            ..run.clone()
        };
        assert_eq!(VerdictValue::parse(&tagged.render()), Some(tagged));
        assert!(VerdictValue::parse(&t.replace("r- ", "r-@invalid ")).is_none());
        let reason_only = VerdictValue {
            reason: Some("r4@999 is diagnostic text".into()),
            ..v.clone()
        };
        assert_eq!(
            VerdictValue::parse(&reason_only.render()),
            Some(reason_only)
        );
        assert!(back.expired("20261127T090001Z") && !back.expired("20261127T085959Z"));
    }

    #[test]
    fn judged_verdict_round_trips_the_built_tree_and_legacy_reason() {
        let head = "1".repeat(40);
        let main = "2".repeat(40);
        let tree = "3".repeat(40);
        for (word, reason) in [
            ("pass", "skipped: integration"),
            ("fail", "step test failed"),
        ] {
            let prefix = format!("{head} {main} {word} build1 builder r2");
            for (token, expected) in [("".into(), None), (format!(" tree={tree}"), Some(&tree))] {
                let text = format!("{prefix}{token} {reason}");
                let value = VerdictValue::parse(&text).unwrap();
                assert_eq!(value.tree.as_ref(), expected);
                assert_eq!(value.reason.as_deref(), Some(reason));
                assert_eq!(value.render(), text);
            }
            let malformed = format!("{prefix} tree=short {reason}");
            let value = VerdictValue::parse(&malformed).unwrap();
            assert!(value.tree.is_none());
            assert_eq!(value.render(), malformed);
        }
    }

    /// hgl-ai#2932: a judged verdict names its base's tree after the scopes. A malformed one
    /// is no evidence, and a displaced or unjudged value carries none.
    #[test]
    fn judged_verdict_round_trips_the_base_tree_after_the_scopes() {
        let (h, m) = ("1".repeat(40), "2".repeat(40));
        let (tree, base) = ("3".repeat(40), "4".repeat(40));
        for scope in [
            "",
            " scope=full",
            " scope=release",
            " scope=full scope=release",
        ] {
            for word in ["pass", "fail"] {
                let text = format!(
                    "{h} {m} {word} b1 lab1 r4@9 tree={tree}{scope} base-tree={base} a reason"
                );
                let mut v = VerdictValue::parse(&text).unwrap();
                assert_eq!(v.base_tree.as_ref(), Some(&base));
                assert_eq!(v.reason.as_deref(), Some("a reason"));
                assert_eq!(v.render(), text);
                v.demote();
                assert!(v.base_tree.is_none());
            }
        }
        let short = format!("{h} {m} pass b1 lab1 r4 tree={tree} base-tree=short");
        assert!(VerdictValue::parse(&short).unwrap().base_tree.is_none());
        let running = format!("{h} {m} running b1 lab1 r4 base-tree={base}");
        assert!(VerdictValue::parse(&running).unwrap().base_tree.is_none());
    }

    /// hgl-ai#1073: a full verdict sits in a key of its own and says `scope=full`; a
    /// path-chosen one never parses as full.
    #[test]
    fn full_verdicts_have_their_own_key_and_scope() {
        let (h, m) = ("1".repeat(40), "2".repeat(40));
        let key = full_verdict_key("demo", 7, "linux", &h, &m, 4);
        assert_ne!(key, verdict_key("demo", 7, "linux", &h, &m, 4));
        assert_ne!(key, full_verdict_key("demo", 7, "linux", &h, &m, 5));
        assert!(key.starts_with(&verdict_prefix("demo", 7)));
        let tree = "3".repeat(40);
        let full = format!("{h} {m} pass b1 lab1 r4@9 tree={tree} scope=full");
        let v = VerdictValue::parse(&full).unwrap();
        assert!(v.full && v.reason.is_none());
        assert_eq!(v.tree.as_ref(), Some(&tree));
        assert_eq!(v.render(), full);
        let failed = format!("{h} {m} fail b1 lab1 r4 scope=full step it failed");
        let v = VerdictValue::parse(&failed).unwrap();
        assert!(v.full);
        assert_eq!(v.reason.as_deref(), Some("step it failed"));
        assert_eq!(v.render(), failed);
        let by_path = VerdictValue::parse(&format!("{h} {m} pass b1 lab1 r4 skipped: it")).unwrap();
        assert!(!by_path.full);
        assert!(!by_path.render().contains("scope=full"));
        // Only a judged value carries the scope.
        let running = VerdictValue {
            word: VerdictWord::Running,
            full: true,
            ..by_path
        };
        assert!(!running.render().contains("scope=full"));
        let not_run = VerdictValue::parse(&format!("{h} - not-run b1 lab1 r4 scope=full")).unwrap();
        assert!(!not_run.full);
        // A displaced writer's full pass keeps only the hint of its build.
        let mut displaced = VerdictValue::parse(&full).unwrap();
        displaced.demote();
        assert_eq!(displaced.word, VerdictWord::Running);
        assert!(!displaced.full && displaced.tree.is_none() && displaced.builder.is_none());
        assert_eq!(displaced.id.as_deref(), Some("b1"));
        assert_eq!(displaced.render(), format!("{h} {m} running b1 - r4"));
    }

    #[test]
    fn a_summary_ran_full_only_with_no_step_chosen_by_path() {
        let mut s = Summary {
            reused: None,
            builder_job: true,
            slot: None,
            worktree: false,
            reoffered_from: None,
            queued_ms: None,
            queue_position: None,
            attempt: None,
            previous_attempts: Vec::new(),
            source_head: None,
            checkout_sha: None,
            tree: None,
            v: BUILD_VERSION,
            id: new_build_id(),
            repo: "demo".into(),
            head: None,
            base: None,
            base_sha: None,
            base_tree: None,
            dirty: false,
            host: "lab1".into(),
            platform: Platform::Linux,
            executor: "local".into(),
            proxy: None,
            requester: None,
            issue: None,
            status: BuildStatus::Pass,
            reason: None,
            not_run_cause: None,
            recipe_rev: Some(2),
            started_at: "20261127T083000Z".into(),
            ended_at: None,
            wall_ms: 10,
            log_dir: "logs".into(),
            steps: vec![StepSummary::new("unit", StepStatus::Pass)],
            total_steps: None,
            errors: vec![],
            errors_total: 0,
            tests: Tests::default(),
            warnings_total: 0,
            warnings: BTreeMap::new(),
            admission: None,
        };
        assert!(s.ran_full());
        let mut it = StepSummary::new("it", StepStatus::Pass);
        it.selection = Some(StepSelection::Full);
        s.steps.push(it);
        assert!(s.ran_full());
        // The nightly's plan of a release cut (hgl-ai#2441) runs every step it names.
        s.steps[1].selection = Some(StepSelection::Nightly);
        assert!(s.ran_full());
        for chosen in [
            StepSelection::Unrelated,
            StepSelection::Matched,
            StepSelection::Unnamed,
            StepSelection::Unavailable,
            StepSelection::Required,
            StepSelection::ReleaseTag,
        ] {
            s.steps[1].selection = Some(chosen);
            assert!(!s.ran_full(), "{chosen:?}");
        }
        s.steps[1].selection = None;
        for skip in [
            TriggerSkip::MainOnly,
            TriggerSkip::ReleaseOnly,
            TriggerSkip::MainReleaseOnly,
            TriggerSkip::TriggerMismatch,
        ] {
            s.steps[1].status = StepStatus::Skipped;
            s.steps[1].trigger_skip = Some(skip);
            assert!(s.ran_full(), "{skip:?}");
        }
        // A non-trigger-excluded step that was skipped (e.g. needs a trigger-excluded step)
        // must not count as full.
        s.steps[1].trigger_skip = None;
        s.steps[1].status = StepStatus::Skipped;
        assert!(!s.ran_full());

        assert_eq!(TriggerSkip::MainReleaseOnly.reason(), "main/release only");
        assert_eq!(
            serde_json::to_string(&TriggerSkip::MainReleaseOnly).unwrap(),
            "\"main-release-only\""
        );

        // hgl-ai#1698: a step that chose its tests from changed paths judged only some of
        // them. Its pass or failure is never a gate verdict, nor full.
        s.steps.truncate(1);
        s.head = Some("a".repeat(40));
        s.base_sha = Some("b".repeat(40));
        assert_eq!(VerdictValue::of(&s).unwrap().word, VerdictWord::Pass);
        s.steps[0].changed_paths = Some(3);
        assert!(s.narrowed() && !s.ran_full());
        for status in [BuildStatus::Pass, BuildStatus::Fail] {
            s.status = status;
            let v = VerdictValue::of(&s).unwrap();
            assert_eq!(v.word, VerdictWord::NotRun, "{status:?}");
            assert!(!v.judged() && !v.full, "{status:?}");
            assert!(v.reason.unwrap().contains("changed path"), "{status:?}");
        }
        let text = serde_json::to_string(&s.steps[0]).unwrap();
        assert!(text.contains("\"changed_paths\":3"), "{text}");
        s.steps[0].changed_paths = None;
        let text = serde_json::to_string(&s.steps[0]).unwrap();
        assert!(!text.contains("changed_paths"), "{text}");
    }

    #[test]
    fn statuses() {
        assert_eq!(
            serde_json::to_string(&BuildStatus::NotRun).unwrap(),
            "\"not-run\""
        );
        assert_eq!(BuildStatus::NotRun.exit_code(), 3);
        assert_eq!(BuildStatus::Pass.exit_code(), 0);
        assert_eq!(BuildStatus::Fail.exit_code(), 1);
        assert!(!BuildStatus::Running.is_final());
        assert_eq!(
            serde_json::to_string(&StepStatus::NotRun).unwrap(),
            "\"not-run\""
        );
        assert_eq!("windows".parse::<Platform>().unwrap(), Platform::Windows);
        assert_eq!(Platform::current().unwrap().as_str(), std::env::consts::OS);
    }

    #[test]
    fn summary_round_trip() {
        let s = Summary {
            reused: None,
            builder_job: false,
            slot: None,
            worktree: false,
            reoffered_from: None,
            queued_ms: None,
            queue_position: None,
            attempt: None,
            previous_attempts: Vec::new(),
            source_head: None,
            checkout_sha: None,
            tree: None,
            v: BUILD_VERSION,
            id: new_build_id(),
            repo: "hgl-ai".into(),
            head: None,
            base: None,
            base_sha: None,
            base_tree: None,
            dirty: false,
            host: "lab1".into(),
            platform: Platform::Linux,
            executor: "local".into(),
            proxy: None,
            requester: None,
            issue: None,
            status: BuildStatus::Fail,
            reason: None,
            not_run_cause: None,
            recipe_rev: Some(2),
            started_at: "20261127T083000Z".into(),
            ended_at: None,
            wall_ms: 10,
            log_dir: "logs".into(),
            steps: vec![StepSummary::new("test", StepStatus::Fail)],
            total_steps: None,
            errors: vec![],
            errors_total: 0,
            tests: Tests::default(),
            warnings_total: 0,
            warnings: BTreeMap::new(),
            admission: None,
        };
        let j = serde_json::to_string(&s).unwrap();
        assert!(!j.contains("dirty"));
        assert!(!j.contains("\"tree\""));
        assert!(!j.contains("\"issue\""));
        assert!(!j.contains("\"total_steps\""));
        assert_eq!(serde_json::from_str::<Summary>(&j).unwrap(), s);
    }

    #[test]
    fn summary_deserializes_legacy_records_without_issue_or_total_steps() {
        let legacy = serde_json::json!({
            "v": 1,
            "id": "20261127-083000-3fa9c1",
            "repo": "hgl-ai",
            "host": "linux192",
            "platform": "linux",
            "executor": "local",
            "status": "running",
            "started_at": "20261127T083000Z",
            "log_dir": "",
            "steps": [{"name": "test", "status": "running"}]
        });
        let s: Summary = serde_json::from_value(legacy).unwrap();
        assert_eq!(s.issue, None);
        assert_eq!(s.total_steps, None);
    }

    #[test]
    fn completion_key_constants() {
        assert_eq!(COMPLETION_PREFIX, "completion.");
        assert_eq!(COMPLETION_KEYS, "completion.>");
        assert_eq!(completion_key("del-1"), "completion.del-1");
        assert_eq!(completion_delivery_key(42), "completion.42");
    }

    fn sample_job(id: &str, notify: Option<&str>) -> BuildJob {
        crate::build_fixture::job(id, "hgl-ai", "w18", notify)
    }

    #[test]
    fn both_gate_classes_precede_routine_work_in_stream_order() {
        let ordinary = sample_job("20261211-120000-aaaaaa", None);
        let mut landing = ordinary.clone();
        landing.verdict = Some("linux".into());
        let mut ready = landing.clone();
        ready.at_ready = true;
        let mut jobs = [(1, &ordinary), (3, &ready), (2, &ready), (4, &landing)];
        jobs.sort_by_key(|(seq, job)| job.queue_order(*seq));
        assert_eq!(jobs.map(|(seq, _)| seq), [4, 2, 3, 1]);
    }

    fn sample_summary(job: &BuildJob, host: &str, status: BuildStatus) -> Summary {
        crate::build_fixture::summary(job, host, status, 60_000)
    }

    /// hgl-ai#2471: a seat's build of a pull request with no base would run every step.
    /// Only that job is refused, and only for a sender that is a seat.
    #[test]
    fn a_seats_pull_request_build_with_no_base_is_refused() {
        let mut job = sample_job("20261219-120000-aaaaaa", None);
        job.issue = 2470;
        job.base = None;
        job.steps = None;
        job.verdict = None;
        let seat = Seat::new("w44").unwrap();
        let why = job.refused_without_base(&seat, true).expect("refused");
        assert!(why.contains("hgl-ai build gate"), "{why}");
        assert!(why.contains("w44"), "{why}");
        // The base, a named step list, a gate, a worktree, no pull request or a
        // measurement is another job.
        let other = |f: &dyn Fn(&mut BuildJob)| {
            let mut j = job.clone();
            f(&mut j);
            assert_eq!(j.refused_without_base(&seat, true), None);
        };
        other(&|j| j.base = Some("a".repeat(40)));
        other(&|j| j.steps = Some(vec!["v3".into()]));
        other(&|j| {
            j.verdict = Some("linux".into());
            j.base = Some("main".into());
        });
        other(&|j| j.worktree = true);
        other(&|j| j.issue = 0);
        other(&|j| j.measurement = true);
        other(&|j| j.worktree_trigger = Some(Trigger::Nightly));
        // The controller, an operator's host and every other sender that is no seat.
        assert_eq!(job.refused_without_base(&seat, false), None);
    }

    /// hgl-ai#1712: a running build's elapsed time counts on from its start between the
    /// step boundaries that write its record; a finished one keeps its own.
    #[test]
    fn a_running_builds_elapsed_time_counts_from_its_start() {
        let job = sample_job("20261207-120000-aaaaaa", None);
        let mut s = sample_summary(&job, "win1", BuildStatus::Running);
        s.wall_ms = 7_200;
        let at = |stamp: &str| crate::parse_stamp(stamp).unwrap();
        assert_eq!(s.wall_ms_at(at("20261207T121500Z")), 15 * 60_000);
        // Never less than the record says (a clock behind the builder's).
        assert_eq!(s.wall_ms_at(at("20261207T115900Z")), 7_200);
        s.started_at = "not a stamp".into();
        assert_eq!(s.wall_ms_at(at("20261207T121500Z")), 7_200);
        for status in [BuildStatus::Pass, BuildStatus::Queued, BuildStatus::Paused] {
            let s = sample_summary(&job, "win1", status);
            assert_eq!(s.wall_ms_at(at("20261207T121500Z")), 60_000, "{status:?}");
        }
    }

    #[test]
    fn protected_build_subjects_and_addresses_are_strictly_partitioned() {
        let b = Seat::new("builder-lab1").unwrap();
        let l = Seat::new("logs-lab1").unwrap();
        let r = reply_seat("20261207-120000-abcdef").unwrap();
        let w = Seat::new("w18").unwrap();
        assert_eq!(builder_label(&b), Some("lab1"));
        assert!(is_builder_inbox(&b));
        assert!(!is_builder_inbox(&l));
        assert!(!is_builder_inbox(&r));
        assert!(!is_builder_inbox(&w));
        assert!(is_logs_address(&l));
        assert!(!is_logs_address(&b));
        assert_eq!(reply_build_id(&r), Some("20261207-120000-abcdef"));
        assert!(is_reply_seat(&r));
        assert!(!is_reply_seat(&w));
        assert!(!is_reply_seat(&Seat::new("r-not-a-build-id").unwrap()));

        assert!(crate::is_builder_note_subject(&w.builder_subject()));
        assert!(!crate::is_builder_note_subject(&w.subject()));
        assert!(!crate::is_builder_note_subject(&w.build_recovery_subject()));
        assert!(crate::is_build_recovery_note_subject(
            &w.build_recovery_subject()
        ));
        assert!(!crate::is_build_recovery_note_subject(&w.builder_subject()));
        assert!(crate::is_protected_build_subject(&w.builder_subject()));
        assert!(crate::is_protected_build_subject(
            &w.build_recovery_subject()
        ));
        assert!(!crate::is_protected_build_subject(&w.subject()));
        assert!(!crate::is_protected_build_subject(&w.owner_subject()));
        assert!(!crate::is_protected_build_subject(&w.screen_subject()));
    }

    #[test]
    fn receipt_generation_round_trips_distinct_delivery_expired_and_recovery_ids() {
        let to = Seat::new("w18").unwrap();
        let other = Seat::new("w19").unwrap();
        let d = ReceiptGeneration::Delivery(42).message_id(&to);
        let e = ReceiptGeneration::Expired(42).message_id(&to);
        let r = ReceiptGeneration::Recovery(42).message_id(&to);
        assert_ne!(d, e);
        assert_ne!(d, r);
        assert_ne!(e, r);
        assert_eq!(
            ReceiptGeneration::from_message_id(&d, &to),
            Some(ReceiptGeneration::Delivery(42))
        );
        assert_eq!(
            ReceiptGeneration::from_message_id(&e, &to),
            Some(ReceiptGeneration::Expired(42))
        );
        assert_eq!(
            ReceiptGeneration::from_message_id(&r, &to),
            Some(ReceiptGeneration::Recovery(42))
        );
        assert_eq!(ReceiptGeneration::from_message_id(&d, &other), None);
        assert_eq!(
            ReceiptGeneration::from_message_id("build-other-42-w18", &to),
            None
        );
    }

    #[test]
    fn build_completion_and_recovery_envelope_validation() {
        let id = "20261207-120000-abcdef";
        let job = sample_job(id, Some("w18"));
        let summary = sample_summary(&job, "lab1", BuildStatus::Pass);
        let comp = BuildCompletion {
            v: BUILD_COMPLETION_VERSION,
            delivery: 10,
            job: job.clone(),
            summary: summary.clone(),
        };
        assert!(comp.check().is_ok());
        let bytes = serde_json::to_vec(&comp).unwrap();
        let digest = completion_digest(&bytes);
        assert!(check_completion_digest(&digest));

        let mut bad_comp = comp.clone();
        bad_comp.summary.status = BuildStatus::Running;
        assert!(bad_comp.check().is_err());
        let mut bad_wt = comp.clone();
        bad_wt.job.worktree = true;
        bad_wt.summary.worktree = true;
        bad_wt.job.full = true;
        assert!(bad_wt.check().is_err());

        // Protected builder receipt validation (both reply_to and notify)
        for recipient in [job.reply_to.clone(), Seat::new("w18").unwrap()] {
            let mut note = crate::Note::new(
                builder_inbox("lab1").unwrap(),
                recipient,
                crate::Kind::Receipt,
                serde_json::to_string(&summary).unwrap(),
            );
            note.repo = Some(job.repo.clone());
            note.head = Some(job.head.clone());
            note.base = job.base.clone();
            assert_eq!(validate_protected_builder_receipt(&note).unwrap(), summary);
        }
        let mut wrong_host = crate::Note::new(
            builder_inbox("lab2").unwrap(),
            job.reply_to.clone(),
            crate::Kind::Receipt,
            serde_json::to_string(&summary).unwrap(),
        );
        wrong_host.repo = Some(job.repo.clone());
        wrong_host.head = Some(job.head.clone());
        assert!(validate_protected_builder_receipt(&wrong_host).is_err());

        // BuildRecovery::Expired (NotRun only)
        let not_run = sample_summary(&job, "lab1", BuildStatus::NotRun);
        let expired = BuildRecovery::Expired {
            v: BUILD_RECOVERY_VERSION,
            through: 10,
            from: "lab1".into(),
            job: job.clone(),
            summary: not_run,
        };
        for recipient in [job.reply_to.clone(), Seat::new("w18").unwrap()] {
            let mut n = crate::Note::new(
                Seat::new("coord").unwrap(),
                recipient,
                crate::Kind::Receipt,
                serde_json::to_string(&expired).unwrap(),
            );
            n.repo = Some(job.repo.clone());
            n.head = Some(job.head.clone());
            n.base = job.base.clone();
            n.issue = job.issue;
            assert!(expired.check(&n).is_ok());
        }
        // Expired with Pass or Fail is rejected
        for bad_status in [BuildStatus::Pass, BuildStatus::Fail] {
            let bad = BuildRecovery::Expired {
                v: BUILD_RECOVERY_VERSION,
                through: 10,
                from: "lab1".into(),
                job: job.clone(),
                summary: sample_summary(&job, "lab1", bad_status),
            };
            let mut n = crate::Note::new(
                Seat::new("coord").unwrap(),
                job.reply_to.clone(),
                crate::Kind::Receipt,
                serde_json::to_string(&bad).unwrap(),
            );
            n.repo = Some(job.repo.clone());
            n.head = Some(job.head.clone());
            n.base = job.base.clone();
            n.issue = job.issue;
            assert!(bad.check(&n).is_err());
        }
        // Raw Summary JSON does not deserialize as BuildRecovery
        assert!(
            serde_json::from_str::<BuildRecovery>(&serde_json::to_string(&summary).unwrap())
                .is_err()
        );

        // BuildRecovery::CompletionRef
        let cref = BuildRecovery::CompletionRef {
            v: BUILD_RECOVERY_VERSION,
            delivery: 10,
            run_rev: 3,
            completion_rev: 2,
            digest,
            host: "lab1".into(),
            job: job.clone(),
        };
        for recipient in [job.reply_to.clone(), Seat::new("w18").unwrap()] {
            let mut n = crate::Note::new(
                Seat::new("coord").unwrap(),
                recipient,
                crate::Kind::Receipt,
                serde_json::to_string(&cref).unwrap(),
            );
            n.repo = Some(job.repo.clone());
            n.head = Some(job.head.clone());
            n.base = job.base.clone();
            n.issue = job.issue;
            assert!(cref.check(&n).is_ok());
        }
        let mut wrong_to = crate::Note::new(
            Seat::new("coord").unwrap(),
            Seat::new("w99").unwrap(),
            crate::Kind::Receipt,
            serde_json::to_string(&cref).unwrap(),
        );
        wrong_to.repo = Some(job.repo.clone());
        wrong_to.head = Some(job.head.clone());
        wrong_to.base = job.base.clone();
        wrong_to.issue = job.issue;
        assert!(cref.check(&wrong_to).is_err());
    }
}
