use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) fn not_run_reason(reason: &str) -> String {
    crate::redact::single_line(reason, 240)
}

/// Summary and warm-job format version.
pub const BUILD_VERSION: u32 = 1;
/// Longest host-local worktree source path a job may carry.
pub const MAX_WORKTREE_SOURCE: usize = 1024;
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("invalid seat name {0:?}: expected ^[a-z0-9][a-z0-9_-]{{0,31}}$")]
    Seat(String),
    #[error("invalid timer name {0:?}: expected ^[a-z0-9][a-z0-9_=-]{{0,63}}$")]
    TimerName(String),
    #[error("invalid state key {0:?}: expected ^[a-zA-Z0-9_./=-]{{1,64}}$")]
    StateKey(String),
    #[error("invalid head {0:?}: expected a full 40-character hexadecimal commit")]
    Head(String),
    #[error("unknown {what} {value:?}")]
    Unknown { what: &'static str, value: String },
    #[error("note: {0}")]
    Note(String),
    #[error("screen: {0}")]
    Screen(String),
}

macro_rules! string_enum {
    ($(#[$m:meta])* $name:ident, $what:literal, { $($(#[$vm:meta])* $var:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { $($(#[$vm])* $var),+ }
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$var),+];
            pub fn as_str(self) -> &'static str { match self { $($name::$var => $s),+ } }
        }
        impl FromStr for $name {
            type Err = ProtoError;
            fn from_str(s: &str) -> Result<Self, ProtoError> {
                match s { $($s => Ok($name::$var),)+ _ => Err(ProtoError::Unknown { what: $what, value: s.to_string() }) }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
        }
    };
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
    reason.strip_prefix("cancelled by ").is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 32
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    }) || reason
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeftFor {
    Train,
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

/// Complete artifact inventory file in the build's artifact directory (hgl-ai#8918).
pub const ARTIFACT_INVENTORY: &str = "artifacts/@artifacts.txt";
/// Default maximum number of artifact paths listed per step and failed attempt (hgl-ai#8981).
pub const DEFAULT_ARTIFACTS_LISTED: usize = 20;

/// Check `artifacts_total` on every step and `first_attempt` of a summary's `steps` array.
/// Returns whether any step or failed attempt is cut.
pub fn check_artifacts_total(steps: &serde_json::Value) -> anyhow::Result<bool> {
    let mut any_cut = false;
    for step in steps.as_array().into_iter().flatten() {
        any_cut |= check_row_artifacts_total(step)?;
        if let Some(first) = step.get("first_attempt").filter(|v| !v.is_null()) {
            any_cut |= check_row_artifacts_total(first)?;
        }
    }
    Ok(any_cut)
}

fn check_row_artifacts_total(row: &serde_json::Value) -> anyhow::Result<bool> {
    let Some(total) = row.get("artifacts_total").filter(|v| !v.is_null()) else {
        return Ok(false);
    };
    let total = total
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("invalid artifacts_total"))?;
    let shown = row
        .get("artifacts")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len) as u64;
    anyhow::ensure!(
        total > shown,
        "artifacts_total must exceed listed artifacts"
    );
    Ok(true)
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
    /// Full count of kept artifacts when `artifacts` is cut (hgl-ai#8918).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts_total: Option<usize>,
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
    /// The most it held that the kernel cannot take back, where that was sampled: the
    /// `peak_bytes` without the page cache. Only the pool's own history keeps it, as
    /// `summary.v1` has no such field (hgl-ai#3068).
    #[serde(skip)]
    pub held_bytes: Option<u64>,
    /// When the builder had that peak, in microseconds of UTC. It orders the runs of a step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_at_us: Option<i64>,
    /// What it held of the step pool, whatever it used and whatever its cap is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_bytes: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_for: Option<LeftFor>,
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
    /// Passed, failed and skipped tests counted for this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_counts: Option<[u64; 3]>,
    /// The complete Cargo log contained no executables for packing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cargo_pack_empty: bool,
    /// Artifacts kept, relative to the run's log directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// Full count of kept artifacts when `artifacts` is cut (hgl-ai#8918).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts_total: Option<usize>,
}

pub const HOST_OOM: &str = "host out of memory";
pub(crate) const FAIL_FAST_STOP: &str = "stopped after another step failed";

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
            held_bytes: None,
            peak_at_us: None,
            reserved_bytes: None,
            cap_bytes: None,
            cache: None,
            cxx_cache: None,
            limit: None,
            reason: None,
            selection: None,
            trigger_skip: None,
            left_for: None,
            changed_paths: None,
            log: None,
            log_bytes: 0,
            errors: 0,
            warnings: 0,
            test_counts: None,
            cargo_pack_empty: false,
            artifacts: Vec::new(),
            artifacts_total: None,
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

impl Tests {
    fn empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Why a build did not run, where the prose in [`Summary::reason`] is not enough for a
/// consumer to tell a request error from a builder failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotRunCause {
    /// The request selected a step the recipe does not define, or that cannot run on the
    /// builder's platform. The requester changes the request; it is not a builder fault.
    InvalidRequest,
    NoBuilder,
    Ended,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRow {
    pub name: String,
    pub mode: String,
    pub key: String,
    #[serde(flatten)]
    pub result: ResourceResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ResourceResult {
    Made { artifact: String, digest: String },
    Taken { artifact: String, digest: String },
    Missing,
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
    /// Why the builder started cold when it expected to reuse a slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_reason: Option<String>,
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
    pub steps: Vec<StepSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<ResourceRow>,
    /// Planned steps for this build's platform (`planned.len()` in the driver).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_steps: Option<u32>,
    /// The first errors, deduplicated (bounded); `errors_total` counts all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<Diag>,
    #[serde(default)]
    pub errors_total: u64,
    #[serde(default, skip_serializing_if = "Tests::empty")]
    pub tests: Tests,
    #[serde(default)]
    pub warnings_total: u64,
    /// Warnings counted by kind (a lint, a `-W` flag, a code).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub warnings: BTreeMap<String, u64>,
    /// Why the builder could not save the C++ cache of a passing build that it saves for
    /// later ones (hgl-ai#6257). Absent where it did, and where none was to be saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cxx_cache_unsaved: Option<String>,
    /// What a running build's next step waits for at the builder's step pool
    /// (hgl-ai#2904); never on a finished build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<AdmissionWait>,
}

/// Which limit holds a step at the builder's step pool (hgl-ai#2904). Processor grants
/// remain charged through completion.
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
    /// handover, or a failed ledger or memory read.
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
/// host has no MemAvailable reading, or no running step's RSS could be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionWait {
    /// Other ready steps in this build waiting for admission, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub other_jobs: BTreeMap<String, usize>,
    /// Jobs held at admission, keyed by run ID and step name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held_jobs: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<usize>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBoot {
    pub at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_at: Option<chrono::DateTime<chrono::Utc>>,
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

/// A build id: `YYYYMMDD-HHMMSS-xxxxxx` (UTC, then 6 hex digits), ordered by start.
pub fn new_build_id() -> String {
    build_id_at(chrono::Utc::now())
}

/// A new build id of a build that starts at `now`.
pub fn build_id_at(now: chrono::DateTime<chrono::Utc>) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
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
