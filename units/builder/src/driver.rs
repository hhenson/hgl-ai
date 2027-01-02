//! The build driver (BUILD-4): a recipe's steps for one platform, each with its
//! needs checked, run by an executor into `<log_dir>/<step>.log`, parsed, and gathered
//! into a [`Summary`]. It stops at the first failing step unless told to keep going.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::build::{
    BUILD_VERSION, BuildStatus, NotRunCause, Platform, StepSummary, Summary, Tests,
};
use crate::utc_now_stamp;
use sha2::{Digest, Sha256};

use crate::exec::{Cancel, CargoPaths, Executor, HostError, Workspace};
use crate::recipe::{Need, Recipe};
use crate::selection;
pub mod admission;
pub use admission::{BuildAdmission, SliceRegistration};
mod capacity;
pub(crate) mod figures;
pub mod known;
pub(crate) mod peaks {
    /// The builds that `build` is measured with. This host builds for one platform, so it is
    /// not named.
    pub(crate) fn scope(build: &serde_json::Value) -> String {
        serde_json::json!([build["repo"], build["unit"], build["purpose"]]).to_string()
    }
}
#[cfg(test)]
mod reserve;
mod schedule;
mod step;
mod weights;
use step::StepContext;
#[cfg(test)]
pub(crate) use step::collect_artifacts;

pub use crate::selection::Trigger;

/// Largest part of a step log that is parsed.
pub const PARSE_LIMIT: u64 = 256 << 20;

/// What the summary says about a run, besides its steps.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub builder_job: bool,
    pub id: String,
    pub repo: String,
    pub head: Option<String>,
    pub base: Option<String>,
    /// The commit `base` resolved to (a job's checkout).
    pub base_sha: Option<String>,
    pub dirty: bool,
    /// Label of the builder or host that runs it.
    pub host: String,
    pub proxy: Option<String>,
    pub requester: Option<String>,
    pub issue: Option<u64>,
    pub recipe_rev: Option<u64>,
    /// A builder job's start, warm or cold (hgl-ai#1065).
    pub slot: Option<crate::build::SlotUse>,
    pub slot_reason: Option<String>,
    /// A worktree build (hgl-ai#1321): a snapshot of a role's worktree, no verdict.
    pub worktree: bool,
    pub reoffered_from: Option<String>,
    /// The job's wait before it started, in milliseconds (hgl-ai#1321).
    pub queued_ms: Option<u64>,
}

/// Only the service's active recipe lookup can authorize a cache writer.
#[derive(Debug, Clone, Default)]
pub enum SdkAuthority {
    #[default]
    ReadOnly,
    /// The job itself uses the current active revision.
    Current,
    /// A review or historical job has a separate active recipe.
    Active(Box<Recipe>),
}

#[derive(Debug, Clone)]
pub struct CxxOrigin {
    /// `None` where the builder has no Git URL of the repository, so no store either.
    pub url: Option<String>,
    pub active: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// A kept gate's separate integration lint, charged to the named recipe row.
    pub integration_lint: Option<crate::Step>,
    pub resources: BTreeMap<(String, String), String>,
    pub cxx_origin: Option<CxxOrigin>,
    pub sdk_authority: SdkAuthority,
    /// The site's step ceiling when the lane runs without a memory pool.
    pub serial_sdk_jobs: Option<usize>,
    /// Resource policy supplied by a native builder lane.
    pub admission: Option<BuildAdmission>,
    /// The builds whose measured peaks count for the steps of this one ([`peaks::scope`]).
    pub measured_as: String,
    /// Only these steps.
    pub only: Option<Vec<String>>,
    /// The plan that the lane made, by step name. A step without a row runs.
    pub plan: Option<BTreeMap<String, selection::StepPlan>>,
    /// The main whose own faults the built-in checks do not hold against the change.
    pub main: Option<std::sync::Arc<known::Main>>,
    /// Keep an explicit omission visible in the plan and in the receipt.
    pub without: Option<String>,
    pub left_out: BTreeSet<String>,
    pub keep_going: bool,
    pub trigger: Trigger,
    /// A gate build: its result is a verdict, so the executor's gate preflight runs first,
    /// whatever chose its steps (a full verdict runs every step, hgl-ai#1073).
    pub gate: bool,
    /// This build targets the configured judge repository (`[builder].judge_repository`).
    pub judge: bool,
    /// Compile the checks package without running its proof commands.
    pub compile_only: bool,
    /// A build run retrying a failed gate needs each selected step's whole suite.
    pub gate_rerun: bool,
    /// A Ready build: its pass is proof a gate can reuse when it has a prepared
    /// comparison base (hgl-ai#2913, #5687).
    pub ready: bool,
    /// Passing step results from an interrupted Ready with identical inputs.
    pub prior_passes: Vec<StepSummary>,
    /// Environment of every step, before the recipe's (the caller's build variables).
    pub env: Vec<(String, String)>,
    /// Cargo paths selected by the caller, independently of the recipe environment.
    pub cargo: Option<CargoPaths>,
    /// Clone URLs resolved by the caller using the same configuration as checkout.
    pub git_urls: BTreeMap<String, String>,
    /// A trial: `CARGO_INCREMENTAL=1` in every step, whatever the recipe says.
    pub incremental: bool,
    /// A trial: the room in GiB for the repository's Rust seeds. Zero clears their store.
    /// `None`: this build neither takes nor saves one.
    pub rust_seed_gib: Option<u32>,
    /// What [`crate::lane::Lane::seed_rust`] began for this build.
    pub rust_seed: Option<std::sync::Arc<crate::exec::RustSeed>>,
    /// Save the artifacts of each step with their directories below the step's own, the
    /// build directory or the checkout, and not by their names alone.
    pub artifact_paths: bool,
    /// What the artifacts of each step may take.
    pub artifact_limit: crate::exec::ArtifactLimit,
    /// How long their copy is tried again after a fault of the host.
    pub waits: crate::waits::Live,
    /// Where the step logs and artifacts go (a local directory).
    pub log_dir: PathBuf,
    /// Resolved package directory (`units/<unit>`, `libs/<lib>`, `kit`, or `.`).
    /// Where absent, derived from `recipe.unit`.
    pub package_dir: Option<String>,
}

impl Options {
    /// No verdict, gate rerun, Ready proof, explicit or full steps, and no
    /// local base. Used by placement to skip strict base markers on unbased
    /// iterations, and for the iteration-specific skip reason.
    pub(crate) fn implicit_iteration(&self) -> bool {
        !self.gate
            && !self.gate_rerun
            && !self.ready
            && self.only.is_none()
            && matches!(
                self.trigger,
                Trigger::PullRequest {
                    base: None,
                    full: false
                }
            )
    }

    fn tracks_profiles(&self) -> bool {
        self.admission.as_ref().is_some_and(|a| a.profiling())
    }

    pub(crate) fn cxx_bypass(&self) -> Option<&'static str> {
        if matches!(self.trigger, Trigger::Nightly | Trigger::ReleaseTag) {
            Some("nightly or release build")
        } else if self
            .env
            .iter()
            .any(|(k, v)| k == "HGL_AI_BUILD_COLD" && v == "1")
        {
            Some("cold build")
        } else {
            None
        }
    }
}

/// The verified commit a marked step compares against, if the build has one.
/// Only a local pull-request build takes its base from the trigger.
pub(crate) fn comparison_base<'a>(
    ws: &'a Workspace,
    opts: &'a Options,
    builder_job: bool,
) -> Option<&'a str> {
    let base = match (&ws.base_sha, &opts.trigger) {
        (Some(sha), _) => Some(sha.as_str()),
        (None, Trigger::PullRequest { base, .. }) if !builder_job => base.as_deref(),
        _ => None,
    };
    base.filter(|s| crate::check_head(s).is_ok())
}

pub(crate) fn checks_unit(judge: bool, unit: Option<&str>) -> bool {
    judge && unit == Some("checks")
}

pub(crate) fn checks_proof_base<'a>(
    recipe: &Recipe,
    ws: &'a Workspace,
    opts: &Options,
    builder_job: bool,
) -> Result<Option<&'a str>, &'static str> {
    if builder_job
        && !opts.compile_only
        && (opts.gate || opts.ready || opts.gate_rerun)
        && checks_unit(opts.judge, recipe.unit.as_deref())
    {
        ws.base_sha
            .as_deref()
            .filter(|sha| crate::check_head(sha).is_ok())
            .map(Some)
            .ok_or("checks proof has no prepared comparison base")
    } else {
        Ok(None)
    }
}

/// Resolve each declared repository through the builder's checkout configuration.
pub fn git_urls(recipe: &Recipe, resolve: impl Fn(&str) -> String) -> BTreeMap<String, String> {
    recipe
        .git_dependencies
        .iter()
        .map(|d| d.repo.as_str())
        .chain(recipe.hgraph_repo())
        .map(|repo| (repo.to_owned(), resolve(repo)))
        .collect()
}

pub(crate) fn needs_hgraph(step: &crate::Step) -> bool {
    step.needs.iter().any(|n| n == "sdk:hgraph-sdks")
}

pub(crate) const SDK_BUILD: std::time::Duration = std::time::Duration::from_secs(3600);
pub(crate) const SDK_WAIT: std::time::Duration = std::time::Duration::from_secs(2 * 3600);

pub fn plan_budget(plan: &[&crate::Step]) -> std::time::Duration {
    // Both attempts of every step (a failed step is retried once).
    let mut limit = plan.iter().map(|s| s.budget()).sum();
    if plan.iter().any(|s| needs_hgraph(s)) {
        limit += SDK_WAIT + SDK_BUILD;
    }
    limit
}

/// A summary with no steps yet.
pub fn start(meta: &Meta, exec: &dyn Executor, log_dir: &Path, status: BuildStatus) -> Summary {
    Summary {
        reused: None,
        builder_job: meta.builder_job,
        slot: meta.slot,
        slot_reason: meta.slot_reason.clone(),
        worktree: meta.worktree,
        reoffered_from: meta.reoffered_from.clone(),
        queued_ms: meta.queued_ms,
        queue_position: None,
        source_head: None,
        checkout_sha: None,
        tree: None,
        v: BUILD_VERSION,
        id: meta.id.clone(),
        repo: meta.repo.clone(),
        head: meta.head.clone(),
        base: meta.base.clone(),
        base_sha: meta.base_sha.clone(),
        dirty: meta.dirty || meta.worktree,
        host: meta.host.clone(),
        platform: exec.platform(),
        executor: exec.kind().to_string(),
        proxy: meta.proxy.clone(),
        requester: meta.requester.clone(),
        issue: meta.issue,
        status,
        reason: None,
        not_run_cause: None,
        recipe_rev: meta.recipe_rev,
        started_at: utc_now_stamp(),
        ended_at: None,
        wall_ms: 0,
        log_dir: log_dir.display().to_string(),
        resources: Vec::new(),
        steps: Vec::new(),
        total_steps: None,
        errors: Vec::new(),
        errors_total: 0,
        tests: Tests::default(),
        warnings_total: 0,
        warnings: BTreeMap::new(),
        cxx_cache_unsaved: None,
        admission: None,
    }
}

pub use crate::client::summary::{cancelled, not_run};

pub(crate) fn sdk_not_run(s: Summary, why: String) -> Summary {
    // Admission reports count the exact host OOM reason, including during preparation.
    if why == crate::build::HOST_OOM {
        not_run(s, why)
    } else {
        not_run(s, format!("sdk:hgraph-sdks: {why}"))
    }
}

/// How [`drive`] ended.
pub struct Driven {
    pub summary: Summary,
    /// The executor lost contact or supervision. The partial build is to be
    /// retried, not reported as failed.
    pub unreachable: bool,
}

/// A build's C++ cache candidate awaiting final publication after `pack`
/// completes (hgl-ai#5707).
pub(crate) struct CxxCandidate {
    store: crate::exec::CxxStore,
    tree: String,
    tracked_profiles: bool,
    build: String,
    repo: String,
}

/// What a passing build saves for later builds once `pack` has passed too.
#[derive(Default)]
pub(crate) struct Candidates {
    pub cxx: Option<CxxCandidate>,
    pub rust: Option<RustCandidate>,
}

pub(crate) struct RustCandidate {
    seed: std::sync::Arc<crate::exec::RustSeed>,
    tree: String,
}

impl RustCandidate {
    /// Save it, and say in the summary why it was not.
    pub(crate) fn finish(self, ws: &Workspace, summary: &mut Summary, cancel: &Cancel) {
        if cancel.is_cancelled() || summary.status != BuildStatus::Pass {
            return;
        }
        let why = match self.seed.publish(ws, &self.tree, cancel) {
            Ok(None) => return,
            Ok(Some(why)) => why.to_owned(),
            Err(error) => error.to_string(),
        };
        tracing::warn!(build = %summary.id, repo = %summary.repo, why, "no Rust seed candidate");
        add_slot_reason(summary, &format!("Rust seed not saved: {why}"));
    }
}

/// The reader of a build's summary sees there how its folder began.
fn add_slot_reason(summary: &mut Summary, text: &str) {
    let text = crate::redact::single_line(text, 160);
    summary.slot_reason = Some(match summary.slot_reason.take() {
        Some(before) => format!("{before}; {text}"),
        None => text,
    });
}

impl CxxCandidate {
    /// Publish it. The answer is why a passing build's cache was not saved, for the
    /// summary ([`Summary::cxx_cache_unsaved`]).
    pub(crate) fn finish(
        self,
        ws: &Workspace,
        status: BuildStatus,
        cancel: &Cancel,
    ) -> Option<String> {
        if cancel.is_cancelled() {
            tracing::warn!(
                build = %self.build,
                repo = %self.repo,
                reason = "build cancelled",
                "skipping C++ cache candidate"
            );
            None
        } else if status != BuildStatus::Pass {
            tracing::warn!(
                build = %self.build,
                repo = %self.repo,
                reason = "packing did not pass",
                "skipping C++ cache candidate"
            );
            None
        } else {
            match self.store.publish(ws, &self.tree, self.tracked_profiles) {
                Ok(unsaved) => unsaved.map(str::to_owned),
                Err(error) => {
                    tracing::warn!(
                        build = %self.build,
                        repo = %self.repo,
                        %error,
                        "skipping C++ cache candidate"
                    );
                    Some(crate::redact::single_line(&error.to_string(), 240))
                }
            }
        }
    }
}

/// The commit that the kit compiles into a program (`BUILD_COMMIT`). The lane sets it
/// for an artifact, drops it from a recipe's `env` and refuses a script that names it.
/// `pack` looks for the commit in the program of a service.
pub const STAMP_ENV: &str = "HGL_AI_BUILD_COMMIT";

/// The variables every step sees: `HGL_AI_BUILD_ID`, `HGL_AI_SRC`, `HGL_AI_BUILD_DIR`,
/// plus `CARGO_TARGET_DIR` and `TMPDIR` inside its build workspace.
pub fn build_env(id: &str, ws: &Workspace) -> Vec<(String, String)> {
    vec![
        ("HGL_AI_BUILD_ID".to_string(), id.to_string()),
        ("HGL_AI_SRC".into(), ws.src.clone()),
        ("HGL_AI_BUILD_DIR".into(), ws.build.clone()),
        ("CARGO_TARGET_DIR".into(), format!("{}/target", ws.build)),
        (
            "CARGO_BUILD_BUILD_DIR".into(),
            format!("{}/intermediates", ws.build),
        ),
        ("TMPDIR".into(), ws.tmp.clone()),
    ]
}

/// Local Cargo outputs are stable for a checkout and its selected toolchain. Cargo
/// fingerprints source changes and serializes concurrent users of the same target.
fn local_cargo_key(ws: &Workspace) -> String {
    let toolchain = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .filter(|t| !t.is_empty())
        .or_else(|| {
            crate::exec::toolchain::read_pin(Path::new(&ws.src))
                .ok()
                .flatten()
                .map(|pin| pin.channel)
        })
        .unwrap_or_else(|| "default".into());
    let mut hash = Sha256::new();
    hash.update(ws.src.as_bytes());
    hash.update([0]);
    hash.update(toolchain.as_bytes());
    hex::encode(&hash.finalize()[..16])
}

/// A builder's Cargo outputs are keyed by its build slot (hgl-ai#1064), which holds one
/// change's checkout, updated in place: Cargo fingerprints what changed since the
/// change's last build. A job without a slot recreates its directory on each checkout.
fn cargo_root(ws: &Workspace, cargo: Option<&CargoPaths>) -> String {
    match cargo {
        Some(CargoPaths::BuilderLease(slot)) => slot.display().to_string(),
        _ if ws.job.is_some() => ws.build.clone(),
        _ => format!("{}/cargo/{}", ws.build, local_cargo_key(ws)),
    }
}

fn cargo_outputs(root: &str, group: Option<&str>) -> [(String, String); 2] {
    let grouped;
    let root = match group {
        Some(name) if name != "default" => {
            grouped = format!("{root}/groups/{name}");
            &grouped
        }
        _ => root,
    };
    [
        ("CARGO_TARGET_DIR".into(), format!("{root}/target")),
        (
            "CARGO_BUILD_BUILD_DIR".into(),
            format!("{root}/intermediates"),
        ),
    ]
}

fn read_log(p: &Path) -> Vec<u8> {
    use std::io::Read;
    let mut b = Vec::new();
    if let Ok(f) = std::fs::File::open(p) {
        let _ = f.take(PARSE_LIMIT).read_to_end(&mut b);
    }
    b
}

/// How many local-path origins a checkout's identity may be followed through.
const MAX_LOCAL_ORIGIN_HOPS: usize = 8;

/// The repository a checkout belongs to, from its `origin` remote. A local-path origin
/// is another checkout: resolve through that checkout's own origin (hgl-ai#2219). Every
/// hop must be a repository root; a plain directory inside another repository's tree is
/// not that repository's checkout (hgl-ai#1196). A remote URL names its repository by the
/// last path segment, without `.git`. `None` when the checkout is not a repository's top
/// level, has no origin, or its origin does not name a repository: a plain directory, a
/// fixture, or a remote Git cannot read.
fn checkout_repo(exec: &dyn Executor, ws: &Workspace) -> Option<String> {
    let git =
        |dir: &str, args: &[&str]| exec.git(dir, args).ok().filter(|o| o.ok).map(|o| o.stdout);
    resolve_checkout_repo(&ws.src, &git)
}

/// Strip Git's output delimiter without trimming path bytes (a Unix path may end
/// with a carriage return before Git's LF).
fn strip_line_ending(out: &str) -> &str {
    let out = out.strip_suffix('\n').unwrap_or(out);
    if cfg!(windows) {
        out.strip_suffix('\r').unwrap_or(out)
    } else {
        out
    }
}

/// Resolve the repository of `dir`, which may be a subdirectory of its checkout.
pub fn repo_at(dir: &str, git: &impl Fn(&str, &[&str]) -> Option<String>) -> Option<String> {
    let root = git(dir, &["rev-parse", "--show-toplevel"])
        .map(|out| strip_line_ending(&out).to_owned())
        .filter(|out| !out.is_empty())
        .unwrap_or_else(|| dir.to_owned());
    resolve_checkout_repo(&root, git)
}

/// Resolve the repository of a checkout root through local-path origins until a remote
/// URL names it. The last usable name is kept when a further hop yields no usable name.
pub fn resolve_checkout_repo(
    start: &str,
    git: &impl Fn(&str, &[&str]) -> Option<String>,
) -> Option<String> {
    if !is_repo_root(git, start) {
        return None;
    }
    let mut dir = start.to_owned();
    let mut seen = BTreeSet::new();
    let mut known = None;
    loop {
        if !seen.insert(dir.clone()) || seen.len() > MAX_LOCAL_ORIGIN_HOPS {
            return known;
        }
        let Some(url) = git(&dir, &["remote", "get-url", "origin"]) else {
            return known;
        };
        let url = strip_line_ending(&url);
        let Some(next) = local_origin_path(url, &dir) else {
            return repo_from_url(url).or(known);
        };
        if let Some(name) = repo_from_path(&next) {
            known = Some(name);
        }
        let Some(next) = local_repo_root(git, &next) else {
            return known;
        };
        dir = next;
    }
}

/// Accept a worktree's top level or the Git directory itself, bare or otherwise.
fn is_repo_root(git: &impl Fn(&str, &[&str]) -> Option<String>, dir: &str) -> bool {
    let Some(prefix) = git(dir, &["rev-parse", "--show-prefix"]) else {
        return false;
    };
    if !strip_line_ending(&prefix).is_empty() {
        return false;
    }
    // Git also reports an empty prefix anywhere under the metadata directory.
    match git(dir, &["rev-parse", "--is-inside-git-dir"])
        .as_deref()
        .map(strip_line_ending)
    {
        Some("false") => true,
        Some("true") => {
            git(dir, &["rev-parse", "--git-dir"]).is_some_and(|out| strip_line_ending(&out) == ".")
        }
        _ => false,
    }
}

/// A local path, or the `<path>.git` Git also resolves a local clone source to.
fn local_repo_root(git: &impl Fn(&str, &[&str]) -> Option<String>, path: &str) -> Option<String> {
    if is_repo_root(git, path) {
        return Some(path.to_owned());
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.ends_with(".git") {
        return None;
    }
    let suffixed = format!("{trimmed}.git");
    is_repo_root(git, &suffixed).then_some(suffixed)
}

/// Whether an origin URL names a local path rather than a remote.
/// A line feed belongs to a local path, as any other byte of it does.
pub fn is_local_origin(url: &str) -> bool {
    if url.starts_with("file://") {
        return true;
    }
    if url.contains("://") {
        return false;
    }
    if url.starts_with('/') || Path::new(url).is_absolute() {
        return true;
    }
    if matches!(url, "." | "..") || url.starts_with("./") || url.starts_with("../") {
        return true;
    }
    !url.is_empty() && !scp_like(url)
}

/// Git's scp-like `[user@]host:path` syntax: a colon before the first slash.
fn scp_like(url: &str) -> bool {
    match (url.find(':'), url.find('/')) {
        (Some(colon), Some(slash)) => colon < slash,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// The path of a local-path origin URL, resolved against the checkout's directory.
/// Remote URLs, including scp-like `host:path`, are not local paths.
fn local_origin_path(url: &str, cwd: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("file://") {
        let path = if rest.starts_with('/') {
            rest.to_owned()
        } else {
            let (_, path) = rest.split_once('/')?;
            format!("/{path}")
        };
        return percent_decode(&path);
    }
    if !is_local_origin(url) {
        return None;
    }
    if url.starts_with('/') || Path::new(url).is_absolute() {
        return Some(url.to_owned());
    }
    Some(Path::new(cwd).join(url).display().to_string())
}

/// The repository name a decoded local checkout path carries, using the host's
/// path basename semantics (a backslash is a filename character on Unix).
fn repo_from_path(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    crate::build::check_repo(name).ok()?;
    Some(name.to_owned())
}

/// Decode `%XX` escapes in a `file://` URL path as Git does.
fn percent_decode(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(high) = bytes.get(i + 1).copied().and_then(hex_digit)
            && let Some(low) = bytes.get(i + 2).copied().and_then(hex_digit)
        {
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A known origin name can be checked before exporting a worktree.
pub fn repo_from_url(url: &str) -> Option<String> {
    if url.lines().count() != 1 {
        return None;
    }
    let last = url.trim_end_matches('/').rsplit(['/', ':']).next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    crate::build::check_repo(name).ok()?;
    Some(name.to_owned())
}

/// Explain why a step-selection request was rejected before any step ran: the
/// underlying error, the exact `build recipe show` command when the build ran against an
/// imported revision, and the valid steps for `platform` (hgl-ai#691).
fn step_rejection_reason(
    recipe: &Recipe,
    meta_repo: &str,
    recipe_rev: Option<u64>,
    platform: Platform,
    err: &crate::recipe::RecipeError,
) -> String {
    let mut msg = match (err, recipe_rev) {
        (crate::recipe::RecipeError::MissingStep(name), Some(rev)) => {
            format!("step {name:?} is not in the imported recipe r{rev}")
        }
        (_, Some(rev)) => format!("{err} (r{rev})"),
        (_, None) => err.to_string(),
    };
    let repo = [meta_repo, recipe.repo.as_str()]
        .into_iter()
        .find(|r| crate::build::check_repo(r).is_ok());
    if let (Some(rev), Some(repo)) = (recipe_rev, repo) {
        msg.push_str(&format!(
            "; run `hgl-ai build recipe show {repo} --rev {rev}`"
        ));
    }
    let valid: Vec<&str> = recipe
        .steps
        .iter()
        .filter(|step| step.applies(platform))
        .map(|step| step.name.as_str())
        .collect();
    if valid.is_empty() {
        msg.push_str(&format!("; no steps for {platform}"));
    } else {
        msg.push_str(&format!("; valid {platform} steps: {}", valid.join(", ")));
    }
    msg
}

/// Why a checkout of `checkout` must not run a recipe for `recipe_repo` recorded as
/// `meta_repo`'s build (hgl-ai#887). Both repositories are named, so the operator can
/// tell which side the wrong one is. `None` when they agree.
pub fn repository_mismatch(meta_repo: &str, recipe_repo: &str, checkout: &str) -> Option<String> {
    if meta_repo == checkout && recipe_repo == checkout {
        return None;
    }
    Some(if meta_repo == recipe_repo {
        format!(
            "the checkout belongs to {checkout}, not {meta_repo}: the {meta_repo} recipe \
             was not run"
        )
    } else {
        format!(
            "the checkout belongs to {checkout}; the build is for {meta_repo} and its \
             recipe for {recipe_repo}: no step ran"
        )
    })
}

/// Read exactly two full object IDs, allowing a leading UTF-8 BOM and CRLF.
fn checkout_ids(stdout: &str) -> Option<(&str, &str)> {
    let mut fields = stdout
        .strip_prefix('\u{feff}')
        .unwrap_or(stdout)
        .split_ascii_whitespace();
    let (sha, tree) = (fields.next()?, fields.next()?);
    if fields.next().is_some() {
        return None;
    }
    crate::check_head(sha).ok()?;
    crate::check_head(tree).ok()?;
    Some((sha, tree))
}

/// Check the materialized input before any step. A clean status alone could be
/// another commit, and HEAD alone could hide stale files in a warm slot.
pub(crate) fn verify_input(
    exec: &dyn Executor,
    ws: &Workspace,
    meta: &Meta,
    sha: &str,
    tree: &str,
) -> Result<Option<String>, HostError> {
    let fail = || HostError::Failed("prepared checkout does not match the requested input".into());
    let value = |out: crate::exec::Out| {
        out.ok
            .then(|| out.stdout.trim_start_matches('\u{feff}').trim().to_owned())
            .ok_or_else(fail)
    };
    let read = |args: &[&str]| value(exec.git(&ws.src, args)?);
    let head = meta.head.as_deref().ok_or_else(fail)?;
    if let Some(base) = &meta.base {
        let start = ws.base_sha.as_deref().ok_or_else(fail)?;
        if crate::check_head(base).is_ok() && base != start {
            return Err(fail());
        }
        let ok = if meta.base_sha.is_some() {
            value(exec.merge_tree(&ws.src, &meta.repo, start, head)?)? == tree
        } else {
            sha == head
        };
        if !ok {
            return Err(fail());
        }
    } else if sha != head || ws.base_sha.is_some() {
        return Err(fail());
    }
    if !read(&[
        "--no-replace-objects",
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ])?
    .is_empty()
        || value(exec.index_tree(&ws.src, &meta.repo)?)? != tree
    {
        return Err(fail());
    }
    // A clean superproject may have skipped initialization (update=none).
    // A space means the submodule is present at the index commit. Git uses
    // '-', '+' or 'U' for an absent, mismatched or conflicted checkout.
    let modules = exec.git(
        &ws.src,
        &[
            "--no-replace-objects",
            "--no-optional-locks",
            "submodule",
            "status",
            "--recursive",
        ],
    )?;
    if !modules.ok
        || modules
            .stdout
            .trim_start_matches('\u{feff}')
            .lines()
            .any(|line| !line.starts_with(' '))
    {
        return Err(fail());
    }
    if meta.worktree {
        let parent = read(&[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            &format!("{head}^"),
        ])?;
        crate::check_head(&parent).map_err(|_| fail())?;
        Ok(Some(parent))
    } else {
        Ok(None)
    }
}

pub fn drive(
    exec: &dyn Executor,
    ws: &Workspace,
    recipe: &Recipe,
    meta: &Meta,
    opts: &Options,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&Summary),
) -> Driven {
    // An ordinary runner has no admission policy and uses one step.
    drive_at_width::<1>(exec, ws, recipe, meta, opts, cancel, progress)
}

/// Drive a build whose final pass depends on a following `pack` step. Returns
/// any ready C++ cache candidate so the caller publishes it only after packing
/// succeeds (hgl-ai#5707).
#[allow(clippy::too_many_arguments)]
pub(crate) fn drive_for_pack(
    exec: &dyn Executor,
    ws: &Workspace,
    recipe: &Recipe,
    meta: &Meta,
    opts: &Options,
    resources: Option<&mut crate::exec::resource::Build<'_>>,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&Summary),
) -> (Driven, Candidates) {
    let mut candidate = Candidates::default();
    let driven = drive_inner::<1>(
        exec,
        ws,
        recipe,
        meta,
        opts,
        cancel,
        progress,
        Some(&mut candidate),
        resources,
    );
    (driven, candidate)
}

fn drive_at_width<const WIDTH: usize>(
    exec: &dyn Executor,
    ws: &Workspace,
    recipe: &Recipe,
    meta: &Meta,
    opts: &Options,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&Summary),
) -> Driven {
    drive_inner::<WIDTH>(exec, ws, recipe, meta, opts, cancel, progress, None, None)
}

#[allow(clippy::too_many_arguments)]
fn drive_inner<const WIDTH: usize>(
    exec: &dyn Executor,
    ws: &Workspace,
    recipe: &Recipe,
    meta: &Meta,
    opts: &Options,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&Summary),
    mut deferred: Option<&mut Candidates>,
    resources: Option<&mut crate::exec::resource::Build<'_>>,
) -> Driven {
    let started = Instant::now();
    let log_dir = opts.log_dir.as_path();
    let mut s = start(meta, exec, log_dir, BuildStatus::Running);
    if resources.is_some() {
        progress(&s);
    }
    let checks_proof_base = match checks_proof_base(recipe, ws, opts, meta.builder_job) {
        Ok(base) => base,
        Err(why) => {
            return Driven {
                summary: not_run(s, why),
                unreachable: false,
            };
        }
    };
    let mut serial;
    let mut recipe = recipe;
    let checked = match &opts.admission {
        Some(policy) => policy.host.check_jobs(recipe, exec.platform()),
        None if exec.kind() == "local" && opts.serial_sdk_jobs.is_none() => {
            serial = recipe.clone();
            let result = figures::Rules::of(0).set_jobs(
                &mut serial,
                exec.platform(),
                std::env::consts::ARCH,
                std::thread::available_parallelism().map_or(usize::MAX, usize::from),
            );
            recipe = &serial;
            result
        }
        None => Ok(()),
    };
    if let Err(why) = checked {
        return Driven {
            summary: not_run(s, why),
            unreachable: false,
        };
    }
    if meta.head.is_some() || meta.base.is_some() {
        // Read both ids from one commit before any recipe step can change the checkout.
        let result = exec.git(
            &ws.src,
            &[
                "show",
                "-s",
                "--no-show-signature",
                "--format=%H %T",
                "HEAD",
                "--",
            ],
        );
        let ids = result
            .as_ref()
            .ok()
            .filter(|out| out.ok)
            .and_then(|out| checkout_ids(&out.stdout));
        let Some((sha, tree)) = ids else {
            let unreachable = matches!(&result, Err(HostError::Unreachable(_)));
            let detail = match result {
                Ok(out) if out.ok => "git show returned invalid commit and tree IDs".into(),
                Ok(out) => {
                    let status = out.code.map_or_else(
                        || "without an exit code".into(),
                        |code| format!("with exit {code}"),
                    );
                    format!("git show failed {status}: {}", out.stderr)
                }
                Err(HostError::Failed(why) | HostError::Unreachable(why)) => {
                    format!("git show: {why}")
                }
            };
            let detail = crate::redact::single_line(&detail, 240);
            return Driven {
                summary: not_run(
                    s,
                    format!("could not identify the prepared checkout: {detail}"),
                ),
                unreachable,
            };
        };
        if meta.builder_job && !opts.gate {
            match verify_input(exec, ws, meta, sha, tree) {
                Ok(source) => s.source_head = source,
                Err(err) => {
                    return Driven {
                        unreachable: matches!(err, HostError::Unreachable(_)),
                        summary: not_run(
                            s,
                            "could not verify the prepared checkout against the requested input",
                        ),
                    };
                }
            }
        }
        s.checkout_sha = Some(sha.to_owned());
        // The caller's mutable edits have no verified root tree.
        if meta.builder_job || !meta.dirty {
            s.tree = Some(tree.to_owned());
        }
    }
    // hgl-ai#887: a local recipe is selected by repository, but the checkout is the
    // caller's. Another repository's checkout fails a recipe's first step (a missing
    // manifest) and would be recorded as that repository's failure. Diagnose it before
    // any step runs. A builder job's checkout is its own repository's by construction.
    if !meta.builder_job
        && let Some(checkout) = checkout_repo(exec, ws)
        && let Some(why) = repository_mismatch(&meta.repo, &recipe.repo, &checkout)
    {
        return Driven {
            summary: not_run(s, why),
            unreachable: false,
        };
    }
    let platform = exec.platform();
    let plan = match recipe.plan(platform, opts.only.as_deref()) {
        Ok(p)
            if p.is_empty()
                && resources
                    .as_ref()
                    .is_some_and(|r| r.job.main_plan.is_some()) =>
        {
            // The checkout is verified. The caller still has to pack the test inputs.
            s.total_steps = Some(0);
            s.status = if cancel.is_cancelled() {
                BuildStatus::Stopped
            } else {
                BuildStatus::Pass
            };
            return Driven {
                summary: s,
                unreachable: false,
            };
        }
        Ok(p) if p.is_empty() => {
            return Driven {
                summary: not_run(
                    s,
                    format!("the recipe of {} has no step for {platform}", recipe.repo),
                ),
                unreachable: false,
            };
        }
        Ok(p) => p,
        Err(e) => {
            // A rejected request names its own steps; a blocked valid step is a
            // `StepStatus::NotRun` entry in `steps` instead.
            if opts.only.is_some() {
                s.not_run_cause = Some(NotRunCause::InvalidRequest);
            }
            return Driven {
                summary: not_run(
                    s,
                    step_rejection_reason(recipe, &meta.repo, meta.recipe_rev, platform, &e),
                ),
                unreachable: false,
            };
        }
    };
    if let Err(e) = std::fs::create_dir_all(log_dir) {
        return Driven {
            summary: not_run(s, format!("{}: {e}", log_dir.display())),
            unreachable: false,
        };
    }
    let mut build_env = opts.env.clone();
    let cargo_root = cargo_root(ws, opts.cargo.as_ref());
    if let Some(CargoPaths::Task { home }) = &opts.cargo {
        build_env.push(("CARGO_HOME".into(), home.display().to_string()));
    }
    let mut planned = if let Some(made) = &opts.plan {
        let row = |step: &crate::Step| made.get(&step.name).copied().unwrap_or_default();
        plan.into_iter().map(|step| (step, row(step))).collect()
    } else {
        selection::plan_release(
            exec,
            ws,
            plan,
            &opts.trigger,
            if opts.gate {
                selection::Purpose::Gate
            } else if opts.ready {
                selection::Purpose::Ready
            } else {
                selection::Purpose::Other
            },
            recipe.named_patterns().as_deref(),
            recipe.release.as_ref().map(|r| r.globs()).as_deref(),
        )
    };
    for (step, plan) in &mut planned {
        if opts.without.as_ref() == Some(&step.name) || opts.left_out.contains(&step.name) {
            *plan = selection::StepPlan {
                omitted: true,
                ..Default::default()
            };
        }
    }
    // Without a comparison base, a strict step is skipped rather than failing
    // with `HGL_AI_BASE_SHA=none`. A `fallback` step still runs its own comparison.
    if comparison_base(ws, opts, meta.builder_job).is_none() {
        for (step, plan) in &mut planned {
            if step.skip_without_base() && !plan.is_skipped() {
                plan.selection = None;
                plan.unbased = true;
            }
        }
    }
    // A step of a gate or of Ready always runs its whole suite (hgl-ai#1698, #3595).
    let changed = if opts.gate || opts.gate_rerun || opts.ready {
        BTreeMap::new()
    } else {
        selection::changed_paths(exec, ws, &planned, &opts.trigger)
    };
    // Those left out are rows of the summary, and never of this count.
    let steps: Vec<_> = planned
        .iter()
        .filter_map(|(step, p)| (!p.is_skipped()).then_some(*step))
        .collect();
    s.total_steps = u32::try_from(steps.len()).ok();
    // Dependencies before the first step, outside every step's profile (hgl-ai#555). A
    // fetch that fails is the builder's, not the change's: the build is not run.
    let runs_a_step = !steps.is_empty();
    let mut staged;
    let opts = if let Some(resources) =
        resources.filter(|_| runs_a_step && !cancel.is_cancelled() && !recipe.resources.is_empty())
    {
        staged = opts.clone();
        let result = resources.stage(&steps, &mut staged, cancel);
        s.wall_ms = started.elapsed().as_millis() as u64;
        if let Err(error) = result {
            return Driven {
                summary: not_run(s, format!("resource staging: {error}")),
                unreachable: false,
            };
        }
        progress(&s);
        &staged
    } else {
        opts
    };
    // The recipe sources a step that runs needs (hgl-ai#636).
    let sources: Vec<_> = recipe
        .sources
        .iter()
        .filter(|src| {
            steps.iter().any(|step| {
                step.needs()
                    .iter()
                    .any(|n| matches!(n, Need::Source(x) if *x == src.name))
            })
        })
        .cloned()
        .collect();
    let needs_sdk = meta.builder_job && steps.iter().any(|step| needs_hgraph(step));
    let mut mirrors = BTreeMap::new();
    for dep in &recipe.git_dependencies {
        if cancel.is_cancelled()
            || !steps.iter().any(|step| {
                step.needs()
                    .iter()
                    .any(|n| matches!(n, Need::Git(name) if *name == dep.name))
            })
        {
            continue;
        }
        let staged = opts
            .git_urls
            .get(&dep.repo)
            .ok_or_else(|| HostError::Failed("no configured clone URL".into()))
            .and_then(|url| exec.stage_git(ws, dep, url));
        match staged {
            Ok(mirror) => {
                mirrors.insert(dep.var(), mirror);
            }
            Err(HostError::Unreachable(_)) => {
                return Driven {
                    summary: s,
                    unreachable: true,
                };
            }
            Err(HostError::Failed(why)) => {
                return Driven {
                    summary: not_run(s, format!("Git dependency {}: {why}", dep.name)),
                    unreachable: false,
                };
            }
        }
    }
    let mut selected_sdk = None;
    if needs_sdk && !cancel.is_cancelled() {
        match exec.provision_hgraph_sdk(
            ws,
            recipe,
            opts,
            mirrors.get("HGL_AI_GIT_COMPILER").map(String::as_str),
            cancel,
            // No step runs yet, so this reaches the build's record and no event.
            &mut |wait| {
                if let Some(wait) = &wait {
                    tracing::info!(build = %s.id, "{}", crate::render::waiting(wait));
                }
                s.admission = wait;
                s.wall_ms = started.elapsed().as_millis() as u64;
                progress(&s);
            },
        ) {
            Ok(selected) => selected_sdk = selected,
            Err(_) if cancel.is_cancelled() => {}
            Err(why) => {
                return Driven {
                    summary: sdk_not_run(s, why),
                    unreachable: false,
                };
            }
        }
    }
    // A stop must reach the scheduler, which records the unfinished steps for requeue.
    let unit = recipe.unit.as_deref().unwrap_or(crate::unit::REPOSITORY);
    let dir = opts
        .package_dir
        .clone()
        .unwrap_or_else(|| crate::unit::dir(crate::unit::package(unit)));
    if runs_a_step && !cancel.is_cancelled() {
        match exec.fetch_dependencies(
            ws,
            &dir,
            opts.cargo.as_ref(),
            crate::exec::FetchInputs {
                steps: &steps,
                sources: &sources,
            },
            log_dir,
            cancel,
        ) {
            Ok(staged) => build_env.extend(staged),
            Err(_) if cancel.is_cancelled() => {}
            Err(why) => {
                return Driven {
                    summary: not_run(s, format!("dependency fetch: {why}")),
                    unreachable: false,
                };
            }
        }
        for dep in recipe.git_dependencies.iter().filter(|dep| dep.cargo) {
            if let Some(mirror) = mirrors.get(&dep.var())
                && !cancel.is_cancelled()
                && let Err(why) = exec.fetch_git_cargo(
                    ws,
                    mirror,
                    opts.cargo.as_ref(),
                    &log_dir.join(format!("fetch-git-{}", dep.name)),
                    cancel,
                )
                && !cancel.is_cancelled()
            {
                return Driven {
                    summary: not_run(s, format!("Git dependency {}: {why}", dep.name)),
                    unreachable: false,
                };
            }
        }
    }
    if runs_a_step
        && !cancel.is_cancelled()
        && meta.builder_job
        && (opts.gate || opts.gate_rerun)
        && let Some(why) =
            exec.gate_preflight(ws, &dir, &log_dir.join("cargo-preflight.log"), cancel)
    {
        return Driven {
            summary: not_run(s, why),
            unreachable: false,
        };
    }
    // Establish the scratch roots on the execution host, before recipe code can
    // change the checkout or its directories. Selection-omitted steps need none.
    let indices: Vec<_> = planned
        .iter()
        .enumerate()
        .filter(|(_, (_, p))| !p.is_skipped())
        .map(|(i, _)| i)
        .collect();
    let scratch_root = if indices.is_empty() || cancel.is_cancelled() {
        ws.tmp.clone()
    } else {
        match exec.prepare_step_dirs(ws, &indices) {
            Ok(root) => root,
            Err(HostError::Failed(why)) => {
                return Driven {
                    summary: not_run(s, format!("step scratch: {why}")),
                    unreachable: false,
                };
            }
            Err(HostError::Unreachable(_)) => {
                return Driven {
                    summary: s,
                    unreachable: true,
                };
            }
        }
    };
    let bypass = opts.cxx_bypass();
    let origin = opts.cxx_origin.as_ref();
    let rust_seed = opts.rust_seed.as_ref();
    if let Some(note) = rust_seed.and_then(|seed| seed.note.as_deref()) {
        add_slot_reason(&mut s, note);
    }
    let has_cxx_steps = recipe.steps.iter().any(|s| s.cxx_cache.is_some());
    // A cold comparison and a nightly must not even fetch the optional tool.
    let mut cxx_tools = BTreeMap::new();
    if meta.builder_job && bypass.is_none() {
        for source in &recipe.sources {
            if !cancel.is_cancelled()
                && planned.iter().any(|(step, plan)| {
                    !plan.is_skipped()
                        && step
                            .cxx_cache
                            .as_ref()
                            .is_some_and(|c| c.source == source.name)
                })
                && let Some(tools) = exec.stage_ccache(ws, source, log_dir, cancel)
            {
                cxx_tools.insert(source.name.clone(), tools);
            }
        }
    }
    let selected: Vec<_> = planned
        .iter()
        .filter_map(|(step, plan)| {
            (!plan.is_skipped() && step.cxx_cache.is_some()).then_some(step.name.as_str())
        })
        .collect();
    let all_tools_staged = planned
        .iter()
        .filter(|(_, plan)| !plan.is_skipped())
        .filter_map(|(step, _)| step.cxx_cache.as_ref())
        .all(|c| cxx_tools.contains_key(&c.source));
    let any_tools_staged = !cxx_tools.is_empty();
    let store = opts
        .cxx_origin
        .as_ref()
        .filter(|_| any_tools_staged && !cancel.is_cancelled())
        .and_then(|o| exec.cxx_store(ws, &recipe.repo, o.url.as_deref()?, cancel));
    let context = StepContext {
        seed: store.as_ref().and_then(|s| s.seed.as_ref()),
        cxx_tools,
        started,
        selected_sdk,
        builder_job: meta.builder_job,
        exec,
        ws,
        tree: s.tree.clone(),
        build_stop: cancel,
        recipe,
        opts,
        build_env,
        mirrors,
        changed,
        cargo_root,
        scratch_root,
        checks_proof_base,
    };
    let mut driven = schedule::run(&context, planned, s, started, cancel, progress, WIDTH);
    let tree = context.tree;
    if opts.incremental
        && let Some(bytes) = exec.incremental_bytes(ws)
    {
        let note = format!("incremental state {} MiB", bytes >> 20);
        tracing::info!(build = %meta.id, repo = %recipe.repo, bytes, "{note}");
        add_slot_reason(&mut driven.summary, &note);
    }
    // A build without a step passes too. Its folder would stand for the tree, and the build
    // that compiles the tree would save none.
    if runs_a_step
        && let (Some(seed), Some(tree)) = (rust_seed, &tree)
        && origin.is_some_and(|o| o.active)
        && !meta.worktree
        && !driven.unreachable
    {
        let pending = RustCandidate {
            seed: seed.clone(),
            tree: tree.clone(),
        };
        match &mut deferred {
            Some(slot) => slot.rust = Some(pending),
            None => pending.finish(ws, &mut driven.summary, cancel),
        }
    }
    // Still under the build slot lease. Only a passing build on the active
    // recipe whose selected cache steps all passed can contribute a candidate.
    if has_cxx_steps && let Some(origin) = &opts.cxx_origin {
        let retained_cxx = driven.summary.steps.iter().any(|step| {
            step.status == crate::build::StepStatus::Pass
                && step.log.is_none()
                && selected.contains(&step.name.as_str())
        });
        let skip = if !origin.active {
            Some("not on the active recipe")
        } else if meta.worktree {
            Some("worktree build")
        } else if driven.unreachable {
            Some("executor unreachable")
        } else if cancel.is_cancelled() {
            Some("build cancelled")
        } else if let Some(why) = bypass {
            Some(why)
        } else if selected.is_empty() {
            Some("no C++ cache steps selected")
        } else if !any_tools_staged && !retained_cxx {
            Some("ccache unavailable")
        } else if driven.summary.status != BuildStatus::Pass
            || !selected.iter().all(|name| {
                driven
                    .summary
                    .steps
                    .iter()
                    .any(|s| s.name == *name && s.status == crate::build::StepStatus::Pass)
            })
        {
            Some("build did not pass")
        } else {
            None
        };
        // This build has a cache that was to be saved, so its summary says why it is not.
        let unsaved = if skip.is_some() {
            None
        } else if retained_cxx {
            Some("a C++ cache step passed in an earlier build")
        } else if !all_tools_staged {
            Some("ccache tool unavailable for a selected step")
        } else if origin.url.is_none() {
            Some("the builder has no Git URL of the repository")
        } else if tree.is_none() || store.is_none() {
            Some("checkout tree or C++ cache store unavailable")
        } else {
            None
        };
        driven.summary.cxx_cache_unsaved = unsaved.map(str::to_owned);
        if let Some(reason) = skip.or(unsaved) {
            tracing::warn!(
                build = %meta.id,
                repo = %recipe.repo,
                reason,
                "skipping C++ cache candidate"
            );
        } else if let (Some(tree), Some(mut store)) = (tree, store) {
            store.seed.take();
            let pending = CxxCandidate {
                store,
                tree,
                tracked_profiles: opts.tracks_profiles(),
                build: meta.id.clone(),
                repo: recipe.repo.clone(),
            };
            if let Some(slot) = &mut deferred {
                slot.cxx = Some(pending);
            } else {
                driven.summary.cxx_cache_unsaved =
                    pending.finish(ws, driven.summary.status, cancel);
            }
        }
    }
    driven
}

#[cfg(test)]
mod scripted;

#[cfg(test)]
fn compiler_recipe() -> Recipe {
    Recipe::parse(include_str!("../tests/fixtures/recipes/hgl-compiler.toml")).unwrap()
}

#[cfg(test)]
mod tests {
    use super::{
        checkout_ids, is_local_origin, is_repo_root, local_origin_path, repo_at, repo_from_url,
        repository_mismatch, resolve_checkout_repo, step_rejection_reason,
    };
    use crate::build::Platform;
    use crate::recipe::Recipe;
    use std::collections::BTreeMap;

    #[test]
    fn checkout_ids_parse_recorded_powershell_output() {
        // Captured from the same recorded PowerShell Git payload on Windows (#1408).
        let stdout =
            "78d88433f52868ac9d2a383dee1c3fb673194ddc 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n";
        let sha = "78d88433f52868ac9d2a383dee1c3fb673194ddc";
        let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        assert_eq!(checkout_ids(stdout), Some((sha, tree)));
        assert_eq!(
            checkout_ids(&format!("\u{feff}{sha} {tree}\r\n")),
            Some((sha, tree))
        );
        assert_eq!(checkout_ids(&format!("{sha} {tree} {sha}\n")), None);
    }

    /// hgl-ai#887: the checkout's repository is read from the last segment of its
    /// origin URL, in each form Git accepts.
    #[test]
    fn an_origin_url_names_its_repository() {
        for (url, want) in [
            ("https://forge.example.test/owner/demo.git", Some("demo")),
            ("https://forge.example.test/owner/demo", Some("demo")),
            ("https://forge.example.test/owner/demo.git/", Some("demo")),
            ("git@forge.example.test:owner/demo.git", Some("demo")),
            ("ssh://git@forge.example.test/owner/demo.git", Some("demo")),
            ("/srv/git/demo.git", Some("demo")),
            ("https://forge.example.test/owner/.git", None),
            ("https://forge.example.test/owner/demo?ref=main", None),
            ("", None),
        ] {
            assert_eq!(repo_from_url(url).as_deref(), want, "{url}");
        }
    }

    /// A fake checkout graph for origin resolution: work-tree roots, bare roots and
    /// their prefixes, and configured origins.
    #[derive(Default)]
    struct FakeGit {
        prefixes: BTreeMap<&'static str, &'static str>,
        origins: BTreeMap<&'static str, &'static str>,
        toplevels: BTreeMap<&'static str, &'static str>,
        git_dirs: BTreeMap<&'static str, &'static str>,
    }

    impl FakeGit {
        fn worktree(mut self, root: &'static str, origin: Option<&'static str>) -> Self {
            self.prefixes.insert(root, "");
            if let Some(origin) = origin {
                self.origins.insert(root, origin);
            }
            self
        }

        fn bare(mut self, root: &'static str, origin: Option<&'static str>) -> Self {
            self.prefixes.insert(root, "");
            self.git_dirs.insert(root, ".");
            if let Some(origin) = origin {
                self.origins.insert(root, origin);
            }
            self
        }

        fn nested(mut self, dir: &'static str, prefix: &'static str) -> Self {
            self.prefixes.insert(dir, prefix);
            self
        }

        fn origin(mut self, dir: &'static str, origin: &'static str) -> Self {
            self.origins.insert(dir, origin);
            self
        }

        fn toplevel(mut self, dir: &'static str, root: &'static str) -> Self {
            self.toplevels.insert(dir, root);
            self
        }

        fn git(&self, dir: &str, args: &[&str]) -> Option<String> {
            match args {
                ["rev-parse", "--show-prefix"] => {
                    self.prefixes.get(dir).map(|prefix| (*prefix).to_owned())
                }
                ["rev-parse", "--is-inside-git-dir"] => self
                    .prefixes
                    .contains_key(dir)
                    .then(|| self.git_dirs.contains_key(dir).to_string()),
                ["rev-parse", "--git-dir"] => self.git_dirs.get(dir).map(|dir| (*dir).to_owned()),
                ["rev-parse", "--show-toplevel"] => {
                    self.toplevels.get(dir).map(|root| (*root).to_owned())
                }
                ["remote", "get-url", "origin"] => {
                    self.origins.get(dir).map(|url| (*url).to_owned())
                }
                _ => None,
            }
        }

        fn resolve(&self, start: &str) -> Option<String> {
            resolve_checkout_repo(start, &|dir, args| self.git(dir, args))
        }
    }

    /// hgl-ai#2219: a local-path origin names another checkout, whose own origin names
    /// the repository; remote, scp-like and bare roots are handled as Git names them.
    #[test]
    fn a_local_origin_resolves_through_its_checkout() {
        let git = FakeGit::default()
            .worktree(
                "/work/hgl-ai",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            )
            .worktree(
                "/work/self-hosted",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            )
            .worktree("/work/hgl_core", Some("file:///work/hgl_core.git"))
            .worktree("/work/review", Some("/work/hgl-ai"))
            .worktree("/work/file", Some("file:///work/self-hosted"))
            .worktree("/work/core-review", Some("/work/hgl_core"))
            .worktree("/work/plain", Some("/work/no-origin"))
            .worktree("/work/plain-relative", Some("../no-origin"))
            .worktree(
                "/work/remote",
                Some("git@forge.example.test:owner/hgl-ai.git"),
            )
            .worktree("/work/bare-source", Some("/work/bare.git"))
            .bare(
                "/work/bare.git",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            );
        for (start, want) in [
            ("/work/review", Some("hgl-ai")),
            ("/work/file", Some("hgl-ai")),
            ("/work/core-review", Some("hgl_core")),
            ("/work/plain", Some("no-origin")),
            ("/work/plain-relative", Some("no-origin")),
            ("/work/remote", Some("hgl-ai")),
            ("/work/bare-source", Some("hgl-ai")),
        ] {
            assert_eq!(git.resolve(start).as_deref(), want, "{start}");
        }
        // A subdirectory resolves from the enclosing checkout root.
        let sub = FakeGit::default()
            .worktree("/work/seat", Some("/work/hgl-ai"))
            .worktree(
                "/work/hgl-ai",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            )
            .toplevel("/work/seat/src/nested", "/work/seat");
        assert_eq!(
            repo_at("/work/seat/src/nested", &|dir, args| sub.git(dir, args)).as_deref(),
            Some("hgl-ai")
        );
    }

    /// hgl-ai#2219: only a repository's own root names it; a plain directory inside
    /// another checkout must not borrow the enclosing checkout's origin (hgl-ai#1196).
    #[test]
    fn a_plain_directory_inside_another_checkout_does_not_borrow_its_origin() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("/work/hgl_core/hgl-ai"))
            .worktree(
                "/work/hgl_core",
                Some("https://forge.example.test/owner/hgl_core.git"),
            )
            .nested("/work/hgl_core/hgl-ai", "hgl-ai/")
            .origin(
                "/work/hgl_core/hgl-ai",
                "https://forge.example.test/owner/hgl_core.git",
            );
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl-ai"));
    }

    /// hgl-ai#2219: a bare repository is a root, but a directory inside it is not.
    #[test]
    fn a_bare_origin_is_a_root_and_its_subdirectory_is_not() {
        let mut git = FakeGit::default().bare("/work/bare.git", None);
        git.prefixes.insert("/work/bare.git/objects", "");
        git.git_dirs
            .insert("/work/bare.git/objects", "/work/bare.git");
        assert!(is_repo_root(
            &|dir, args| git.git(dir, args),
            "/work/bare.git"
        ));
        assert!(!is_repo_root(
            &|dir, args| git.git(dir, args),
            "/work/bare.git/objects"
        ));
    }

    /// hgl-ai#2219: a further hop with no usable name must not erase a known mismatch.
    #[test]
    fn a_known_identity_survives_a_later_hop_with_no_usable_name() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("/work/hgl_core"))
            .worktree("/work/hgl_core", Some("/work/core store.git"))
            .bare("/work/core store.git", None);
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl_core"));
        let unrelated = FakeGit::default()
            .worktree("/work/review", Some("/work/hgl_core"))
            .worktree(
                "/work/hgl_core",
                Some("https://forge.example.test/owner/.git"),
            );
        assert_eq!(
            unrelated.resolve("/work/review").as_deref(),
            Some("hgl_core")
        );
    }

    /// hgl-ai#2219: Git treats an unprefixed relative origin as a local path and keeps
    /// scp-like `host:path` URLs remote.
    #[test]
    fn an_unprefixed_relative_origin_is_a_local_path() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("cache/source-cache"))
            .worktree(
                "/work/review/cache/source-cache",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            )
            .worktree(
                "/work/scp",
                Some("git@forge.example.test:owner/hgl_core.git"),
            );
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl-ai"));
        assert_eq!(git.resolve("/work/scp").as_deref(), Some("hgl_core"));
        assert_eq!(
            local_origin_path("cache/source-cache", "/work/review").as_deref(),
            Some("/work/review/cache/source-cache")
        );
        assert_eq!(
            local_origin_path("git@forge.example.test:owner/hgl-ai.git", "/work"),
            None
        );
    }

    /// hgl-ai#2219: a `file://` origin decodes `%XX` escapes and accepts its local host.
    #[test]
    fn a_file_origin_decodes_escaped_paths_and_localhost() {
        let git = FakeGit::default()
            .worktree(
                "/work/review",
                Some("file://localhost/work/space%20dir/source-cache"),
            )
            .worktree(
                "/work/space dir/source-cache",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            );
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl-ai"));
        assert_eq!(
            local_origin_path("file:///work/space%20dir/source-cache", "/work").as_deref(),
            Some("/work/space dir/source-cache")
        );
    }

    #[test]
    fn a_file_origin_preserves_percent_signs_outside_valid_escapes() {
        for url in [
            "file:///work/100%/source-cache",
            "file:///work/100%%2Fsource-cache",
        ] {
            let git = FakeGit::default()
                .worktree("/work/review", Some(url))
                .worktree(
                    "/work/100%/source-cache",
                    Some("https://forge.example.test/owner/hgl-ai.git"),
                );
            assert_eq!(
                git.resolve("/work/review").as_deref(),
                Some("hgl-ai"),
                "{url}"
            );
        }
        for path in ["%", "%2", "%2g", "%zz"] {
            assert_eq!(super::percent_decode(path).as_deref(), Some(path));
        }
    }

    /// hgl-ai#2219: a clone source may omit the `.git` suffix of a bare repository.
    #[test]
    fn a_local_origin_may_omit_a_bare_repositorys_git_suffix() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("/work/cache-mirror"))
            .bare(
                "/work/cache-mirror.git",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            );
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl-ai"));
    }

    /// hgl-ai#2219: an encoded file URL still derives the fallback name from the
    /// decoded checkout path when its bare origin has no origin remote.
    #[test]
    fn a_file_origin_falls_back_to_the_decoded_checkout_name() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("file:///work/hgl%5Fcore.git"))
            .bare("/work/hgl_core.git", None);
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl_core"));
    }

    /// hgl-ai#2219: Git's line terminator is all that is stripped from a worktree root
    /// or origin path; a trailing space belongs to the path.
    #[test]
    fn a_trailing_space_checkout_path_is_preserved() {
        let git = FakeGit::default()
            .worktree(
                "/work/core checkout ",
                Some("https://forge.example.test/owner/hgl_core.git"),
            )
            .toplevel("/work/core checkout ", "/work/core checkout \n");
        assert_eq!(
            repo_at("/work/core checkout ", &|dir, args| git.git(dir, args)).as_deref(),
            Some("hgl_core")
        );
        let nested = FakeGit::default()
            .worktree("/work/review", Some("/work/core checkout "))
            .worktree(
                "/work/core checkout ",
                Some("https://forge.example.test/owner/hgl_core.git"),
            );
        assert_eq!(nested.resolve("/work/review").as_deref(), Some("hgl_core"));
    }

    /// hgl-ai#2219: a literal trailing carriage return is part of a Unix checkout
    /// name; only Git's LF output delimiter is stripped.
    #[test]
    fn a_trailing_carriage_return_checkout_path_is_preserved() {
        let git = FakeGit::default()
            .worktree(
                "/work/core checkout \r",
                Some("https://forge.example.test/owner/hgl_core.git"),
            )
            .toplevel("/work/core checkout \r", "/work/core checkout \r\n");
        assert_eq!(
            repo_at("/work/core checkout \r", &|dir, args| git.git(dir, args)).as_deref(),
            Some("hgl_core")
        );
        let nested = FakeGit::default()
            .worktree("/work/review", Some("/work/core checkout \r"))
            .worktree(
                "/work/core checkout \r",
                Some("https://forge.example.test/owner/hgl_core.git"),
            );
        assert_eq!(nested.resolve("/work/review").as_deref(), Some("hgl_core"));
    }

    /// hgl-ai#2219: a literal trailing LF in a local origin path survives; the Git
    /// delimiter is stripped only once.
    #[test]
    fn a_trailing_newline_in_a_local_origin_path_is_preserved() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("/work/core checkout\n\n"))
            .worktree(
                "/work/core checkout\n",
                Some("https://forge.example.test/owner/hgl_core.git"),
            );
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl_core"));
    }

    /// hgl-ai#2266: any number of line feeds, in a path and in a `file://` URL.
    #[test]
    fn line_feeds_in_a_local_origin_path_are_preserved() {
        for origin in [
            "/work/core\n checkout\n\n\n",
            "file:///work/core\n checkout\n\n\n",
            "../core\n checkout\n\n\n",
        ] {
            let git = FakeGit::default()
                .worktree("/work/review", Some(origin))
                .worktree(
                    "/work/core\n checkout\n\n",
                    Some("https://forge.example.test/owner/hgl_core.git\n"),
                )
                .worktree(
                    "/work/review/../core\n checkout\n\n",
                    Some("https://forge.example.test/owner/hgl_core.git\n"),
                );
            assert_eq!(
                git.resolve("/work/review").as_deref(),
                Some("hgl_core"),
                "{origin:?}"
            );
        }
        assert!(!is_local_origin(""));
        assert!(!is_local_origin("https://forge.example.test/a\nb/demo"));
        assert_eq!(repo_from_url("https://forge.example.test/a\nb/demo"), None);
    }

    /// hgl-ai#2219: a backslash is part of a Unix filename, not a path separator.
    #[cfg(unix)]
    #[test]
    fn a_backslash_is_part_of_a_local_checkout_name_on_unix() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("file:///work/mirror%5Chgl_core.git"))
            .bare("/work/mirror\\hgl_core.git", None);
        assert_eq!(git.resolve("/work/review"), None);
    }

    /// hgl-ai#2219: a local origin whose first slash precedes its colon is a local
    /// path, as Git reads it; an scp-like host comes before any slash.
    #[test]
    fn a_relative_origin_with_a_slash_before_a_colon_is_a_local_path() {
        let git = FakeGit::default()
            .worktree("/work/review", Some("cache/source:mirror"))
            .worktree(
                "/work/review/cache/source:mirror",
                Some("https://forge.example.test/owner/hgl-ai.git"),
            );
        assert_eq!(git.resolve("/work/review").as_deref(), Some("hgl-ai"));
        assert_eq!(
            local_origin_path("cache/source:mirror", "/work/review").as_deref(),
            Some("/work/review/cache/source:mirror")
        );
        assert_eq!(local_origin_path("host:owner/name", "/work"), None);
        assert!(is_local_origin("cache/source:mirror"));
        assert!(!is_local_origin("git@host:owner/name"));
    }

    /// hgl-ai#887: a mismatch names both repositories; agreement is no diagnosis.
    #[test]
    fn a_repository_mismatch_names_both_repositories() {
        assert_eq!(repository_mismatch("demo", "demo", "demo"), None);
        let why = repository_mismatch("hgl-compiler", "hgl-compiler", "hgl_core").unwrap();
        assert!(
            why.contains("hgl_core") && why.contains("hgl-compiler"),
            "{why}"
        );
        let why = repository_mismatch("hgl-compiler", "hgl_core", "hgl_core").unwrap();
        assert!(
            why.contains("hgl_core") && why.contains("hgl-compiler"),
            "{why}"
        );
        let why = repository_mismatch("hgl-ai", "hgl-compiler", "hgl_core").unwrap();
        for repo in ["hgl_core", "hgl-compiler", "hgl-ai"] {
            assert!(why.contains(repo), "{repo}: {why}");
        }
    }

    /// hgl-ai#691: unknown, platform-mismatched, and syntactically invalid step requests
    /// report the valid steps for the target platform and the exact inspection command.
    #[test]
    fn step_rejection_lists_valid_platform_steps_and_inspection_command() {
        let recipe = Recipe::parse(
            r#"
repo = "hgraph"
[[step]]
name = "deps"
run = "true"
platforms = ["linux"]

[[step]]
name = "configure"
run = "true"

[[step]]
name = "macos-only"
run = "true"
platforms = ["macos"]

[[step]]
name = "test"
run = "true"
platforms = ["linux", "macos"]
"#,
        )
        .unwrap();

        let err = recipe
            .plan(Platform::Linux, Some(&["list".into()]))
            .unwrap_err();
        let why = step_rejection_reason(&recipe, "hgraph", Some(36190), Platform::Linux, &err);
        assert_eq!(
            why,
            "step \"list\" is not in the imported recipe r36190; run `hgl-ai build recipe show hgraph --rev 36190`; valid linux steps: deps, configure, test"
        );

        let err = recipe
            .plan(Platform::Linux, Some(&["macos-only".into()]))
            .unwrap_err();
        let why = step_rejection_reason(&recipe, "hgraph", Some(36190), Platform::Linux, &err);
        assert_eq!(
            why,
            "recipe: step \"macos-only\" does not run on linux (r36190); run `hgl-ai build recipe show hgraph --rev 36190`; valid linux steps: deps, configure, test"
        );

        let err = recipe
            .plan(Platform::Macos, Some(&["Bad\x1b\n".into()]))
            .unwrap_err();
        let why = step_rejection_reason(&recipe, "hgraph", Some(36190), Platform::Macos, &err);
        assert!(!why.contains("Bad") && !why.contains('\x1b'), "{why}");
        assert_eq!(
            why,
            "recipe: invalid requested step name (r36190); run `hgl-ai build recipe show hgraph --rev 36190`; valid macos steps: configure, macos-only, test"
        );

        let err = recipe
            .plan(Platform::Windows, Some(&["deps".into()]))
            .unwrap_err();
        let why = step_rejection_reason(&recipe, "hgraph", None, Platform::Windows, &err);
        assert_eq!(
            why,
            "recipe: step \"deps\" does not run on windows; valid windows steps: configure"
        );

        let windows_only = Recipe::parse(
            "repo = \"demo\"\n[[step]]\nname = \"win\"\nrun = \"true\"\nplatforms = [\"windows\"]\n",
        )
        .unwrap();
        let err = windows_only
            .plan(Platform::Linux, Some(&["help".into()]))
            .unwrap_err();
        let why = step_rejection_reason(&windows_only, "demo", Some(5), Platform::Linux, &err);
        assert_eq!(
            why,
            "step \"help\" is not in the imported recipe r5; run `hgl-ai build recipe show demo --rev 5`; no steps for linux"
        );
    }

    #[test]
    fn driver_skips_main_release_only_step_on_pr_and_reports_reason() {
        use std::path::Path;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::build::{BuildStatus, StepStatus, TriggerSkip};

        use super::scripted::Script;
        use super::{Meta, Options, Trigger};
        use crate::exec::{Cancel, StepRun, StepSpec, Workspace};

        let tmp = tempfile::tempdir().unwrap();
        let recipe = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "unit"
run = "true"
[[step]]
name = "package-musl"
run = "true"
on = ["main", "release"]
needs = ["tool:musl-gcc"]
"#,
        )
        .unwrap();
        let ws = Workspace {
            src: tmp.path().display().to_string(),
            build: tmp.path().display().to_string(),
            tmp: tmp.path().display().to_string(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        };
        let meta = Meta {
            id: "20261207-180000-000001".into(),
            repo: "demo".into(),
            host: "lab1".into(),
            ..Meta::default()
        };

        // PR build skips package-musl and reports "(main/release only)".
        let count = AtomicUsize::new(0);
        let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
            count.fetch_add(1, Ordering::SeqCst);
            std::fs::write(log, b"ok\n").unwrap();
            StepRun {
                exit: Some(0),
                ..StepRun::default()
            }
        });
        let pr_opts = Options {
            trigger: Trigger::PullRequest {
                base: None,
                full: true,
            },
            log_dir: tmp.path().join("pr-logs"),
            ..Options::default()
        };
        let pr = super::drive(
            &exec,
            &ws,
            &recipe,
            &meta,
            &pr_opts,
            &Cancel::default(),
            &mut |_| {},
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(pr.summary.status, BuildStatus::Pass);
        assert_eq!(pr.summary.steps[0].status, StepStatus::Pass);
        assert_eq!(pr.summary.steps[1].status, StepStatus::Skipped);
        assert_eq!(pr.summary.steps[1].selection, None);
        assert_eq!(
            pr.summary.steps[1].trigger_skip,
            Some(TriggerSkip::MainReleaseOnly)
        );
        let text = crate::summary::render(&pr.summary);
        assert!(
            text.contains("steps: 1 passed, 0 failed, 1 skipped"),
            "{text}"
        );
        assert!(
            text.contains("skipped        - (main/release only)"),
            "{text}"
        );

        // Main build (Trigger::Full) runs package-musl too.
        let main_opts = Options {
            trigger: Trigger::Full,
            log_dir: tmp.path().join("main-logs"),
            ..Options::default()
        };
        let main = super::drive(
            &exec,
            &ws,
            &recipe,
            &meta,
            &main_opts,
            &Cancel::default(),
            &mut |_| {},
        );
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(main.summary.status, BuildStatus::Pass);
        assert_eq!(main.summary.steps[1].status, StepStatus::Pass);

        // Regression (hgl-ai#1385): a selected downstream step that is skipped because its
        // trigger-excluded prerequisite did not run must NOT count as ran_full() / scope=full,
        // and the verdict must list both skipped steps.
        let dep_recipe = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "musl"
run = "true"
on = ["main", "release"]
[[step]]
name = "package-check"
run = "true"
needs = ["step:musl"]
"#,
        )
        .unwrap();
        let dep_meta = Meta {
            head: Some("a".repeat(40)),
            base_sha: Some("b".repeat(40)),
            ..meta
        };
        let dep = super::drive(
            &exec,
            &ws,
            &dep_recipe,
            &dep_meta,
            &pr_opts,
            &Cancel::default(),
            &mut |_| {},
        );
        assert_eq!(dep.summary.status, BuildStatus::Pass);
        assert_eq!(dep.summary.steps[0].status, StepStatus::Skipped);
        assert_eq!(
            dep.summary.steps[0].trigger_skip,
            Some(TriggerSkip::MainReleaseOnly)
        );
        assert_eq!(dep.summary.steps[1].status, StepStatus::Skipped);
        assert_eq!(dep.summary.steps[1].trigger_skip, None);
        assert_eq!(
            dep.summary.steps[1].reason.as_deref(),
            Some("needs step musl, which did not pass")
        );
        assert!(
            !dep.summary.ran_full(),
            "dependent skipped step must not produce scope=full"
        );
    }
}
