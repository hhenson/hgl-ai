//! The build driver (BUILD-4): a recipe's steps for one platform, each with its
//! needs checked, run by an executor into `<log_dir>/<step>.log`, parsed, and gathered
//! into a [`Summary`]. It stops at the first failing step unless told to keep going.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use hgl_ai_proto::build::{BUILD_VERSION, BuildStatus, NotRunCause, Platform, Summary, Tests};
use hgl_ai_proto::utc_now_stamp;
use sha2::{Digest, Sha256};

use crate::exec::{Cancel, CargoPaths, Executor, HostError, Workspace};
use crate::recipe::{Need, Recipe};
use crate::selection;
pub(crate) mod admission;
pub use admission::{BuildAdmission, SliceRegistration};
mod capacity;
#[cfg(target_os = "macos")]
mod mac_cpu;
mod peaks;
mod schedule;
mod step;
use step::StepContext;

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
    pub slot: Option<hgl_ai_proto::build::SlotUse>,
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

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub sdk_authority: SdkAuthority,
    /// Resource policy supplied by a native builder lane.
    pub admission: Option<BuildAdmission>,
    /// Only these steps.
    pub only: Option<Vec<String>>,
    pub keep_going: bool,
    pub trigger: Trigger,
    /// A gate build: its result is a verdict, so the executor's gate preflight runs first,
    /// whatever chose its steps (a full verdict runs every step, hgl-ai#1073).
    pub gate: bool,
    /// Environment of every step, before the recipe's (the caller's build variables).
    pub env: Vec<(String, String)>,
    /// Cargo paths selected by the caller, independently of the recipe environment.
    pub cargo: Option<CargoPaths>,
    /// Clone URLs resolved by the caller using the same configuration as checkout.
    pub git_urls: BTreeMap<String, String>,
    /// Where the step logs and artifacts go (a local directory).
    pub log_dir: PathBuf,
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

pub(crate) fn plan_budget(plan: &[&crate::Step]) -> std::time::Duration {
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
        steps: Vec::new(),
        total_steps: None,
        errors: Vec::new(),
        errors_total: 0,
        tests: Tests::default(),
        warnings_total: 0,
        warnings: BTreeMap::new(),
    }
}

pub use hgl_ai_build_client::summary::{cancelled, not_run};

pub(crate) fn sdk_not_run(s: Summary, why: String) -> Summary {
    // Admission reports count the exact host OOM reason, including during preparation.
    if why == hgl_ai_proto::build::HOST_OOM {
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
/// is another checkout: resolve through that checkout's own origin (hgl-ai#2219). A
/// remote URL names its repository by the last path segment, without `.git`. `None` when
/// the checkout is not a repository's top level, has no origin, or its origin does not
/// name a repository: a plain directory, a fixture, or a remote Git cannot read. A plain
/// directory inside another repository's tree is not that repository's checkout
/// (hgl-ai#1196).
fn checkout_repo(exec: &dyn Executor, ws: &Workspace) -> Option<String> {
    // An empty prefix is the top level. Git reports it relative to `ws.src`, so no path
    // spelling (a symlinked temp dir, a remote host's) has to match.
    exec.git(&ws.src, &["rev-parse", "--show-prefix"])
        .ok()
        .filter(|o| o.ok && o.stdout.trim().is_empty())?;
    resolve_origin(&ws.src, |dir| {
        exec.git(dir, &["remote", "get-url", "origin"])
            .ok()
            .filter(|o| o.ok)
            .map(|o| o.stdout.trim().to_owned())
    })
}

/// Follow `origin` through local checkouts until a remote URL names the repository.
fn resolve_origin(start: &str, origin: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut dir = start.to_owned();
    let mut seen = BTreeSet::new();
    let mut fallback = None;
    loop {
        if !seen.insert(dir.clone()) || seen.len() > MAX_LOCAL_ORIGIN_HOPS {
            return fallback;
        }
        let Some(url) = origin(&dir) else {
            return fallback;
        };
        match local_origin_path(&url, &dir) {
            Some(next) => {
                fallback = repo_from_url(&url);
                dir = next;
            }
            None => return repo_from_url(&url),
        }
    }
}

/// The path of a local-path origin URL, resolved against the checkout's directory.
/// Remote URLs, including scp-like `host:path`, are not local paths.
fn local_origin_path(url: &str, cwd: &str) -> Option<String> {
    if url.lines().count() != 1 {
        return None;
    }
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("file://") {
        let path = if rest.starts_with('/') {
            rest
        } else if let Some(path) = rest.strip_prefix("localhost")
            && path.starts_with('/')
        {
            path
        } else {
            return None;
        };
        return Some(path.to_owned());
    }
    if url.starts_with('/') || std::path::Path::new(url).is_absolute() {
        return Some(url.to_owned());
    }
    if matches!(url, "." | "..") || url.starts_with("./") || url.starts_with("../") {
        return Some(Path::new(cwd).join(url).display().to_string());
    }
    None
}

/// A known origin name can be checked before exporting a worktree.
pub fn repo_from_url(url: &str) -> Option<String> {
    if url.lines().count() != 1 {
        return None;
    }
    let last = url.trim_end_matches('/').rsplit(['/', ':']).next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    hgl_ai_proto::build::check_repo(name).ok()?;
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
        .find(|r| hgl_ai_proto::build::check_repo(r).is_ok());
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
    hgl_ai_proto::check_head(sha).ok()?;
    hgl_ai_proto::check_head(tree).ok()?;
    Some((sha, tree))
}

/// Check the materialized input before any step. A clean status alone could be
/// another commit, and HEAD alone could hide stale files in a warm slot.
fn verify_input(
    exec: &dyn Executor,
    ws: &Workspace,
    meta: &Meta,
    sha: &str,
    tree: &str,
) -> Result<Option<String>, HostError> {
    let fail = || HostError::Failed("prepared checkout does not match the requested input".into());
    let read = |args: &[&str]| {
        let out = exec.git(&ws.src, args)?;
        out.ok
            .then(|| out.stdout.trim_start_matches('\u{feff}').trim().to_owned())
            .ok_or_else(fail)
    };
    let head = meta.head.as_deref().ok_or_else(fail)?;
    if let Some(base) = &meta.base {
        let start = ws.base_sha.as_deref().ok_or_else(fail)?;
        if (hgl_ai_proto::check_head(base).is_ok() && base != start)
            || read(&[
                "--no-replace-objects",
                "merge-tree",
                "--write-tree",
                "--no-messages",
                start,
                head,
            ])? != tree
        {
            return Err(fail());
        }
    } else if sha != head || ws.base_sha.is_some() {
        return Err(fail());
    }
    if !read(&[
        "--no-replace-objects",
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ])?
    .is_empty()
        || read(&["--no-replace-objects", "write-tree"])? != tree
    {
        return Err(fail());
    }
    // A clean superproject may have skipped initialization (update=none).
    // A space means the submodule is present at the index commit. Git uses
    // '-', '+' or 'U' for an absent, mismatched or conflicted checkout.
    let modules = exec.git(
        &ws.src,
        &["--no-replace-objects", "submodule", "status", "--recursive"],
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
        hgl_ai_proto::check_head(&parent).map_err(|_| fail())?;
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

fn drive_at_width<const WIDTH: usize>(
    exec: &dyn Executor,
    ws: &Workspace,
    recipe: &Recipe,
    meta: &Meta,
    opts: &Options,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&Summary),
) -> Driven {
    let started = Instant::now();
    let log_dir = opts.log_dir.as_path();
    let mut s = start(meta, exec, log_dir, BuildStatus::Running);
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
            let detail = hgl_ai_proto::redact::single_line(&detail, 240);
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
    let planned = selection::plan(
        exec,
        ws,
        plan,
        &opts.trigger,
        recipe.named_patterns().as_deref(),
    );
    // A gate step always runs its whole suite (hgl-ai#1698).
    let changed = if opts.gate {
        BTreeMap::new()
    } else {
        selection::changed_paths(exec, ws, &planned, &opts.trigger)
    };
    s.total_steps = u32::try_from(planned.len()).ok();
    // Dependencies before the first step, outside every step's profile (hgl-ai#555). A
    // fetch that fails is the builder's, not the change's: the build is not run.
    let runs_a_step = planned.iter().any(|(_, p)| !p.is_skipped());
    // The recipe sources a step that runs needs (hgl-ai#636).
    let sources: Vec<_> = recipe
        .sources
        .iter()
        .filter(|src| {
            planned.iter().any(|(step, p)| {
                !p.is_skipped()
                    && step
                        .needs()
                        .iter()
                        .any(|n| matches!(n, Need::Source(x) if *x == src.name))
            })
        })
        .cloned()
        .collect();
    let needs_sdk = meta.builder_job
        && planned
            .iter()
            .any(|(step, p)| !p.is_skipped() && needs_hgraph(step));
    let mut mirrors = BTreeMap::new();
    for dep in &recipe.git_dependencies {
        if cancel.is_cancelled()
            || !planned.iter().any(|(step, p)| {
                !p.is_skipped()
                    && step
                        .needs()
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
    if runs_a_step && !cancel.is_cancelled() {
        match exec.fetch_dependencies(ws, opts.cargo.as_ref(), &sources, log_dir, cancel) {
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
        && opts.gate
        && let Some(why) = exec.gate_preflight(ws, &log_dir.join("cargo-preflight.log"), cancel)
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
    // A cold comparison and a nightly must not even fetch the optional tool.
    let mut cxx_tools = BTreeMap::new();
    if meta.builder_job
        && !matches!(opts.trigger, Trigger::Nightly | Trigger::ReleaseTag)
        && !opts
            .env
            .iter()
            .any(|(k, v)| k == "HGL_AI_BUILD_COLD" && v == "1")
    {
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
    let context = StepContext {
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
    };
    let width = opts.admission.as_ref().map_or(WIDTH, |a| a.width);
    schedule::run(&context, planned, s, started, cancel, progress, width)
}

#[cfg(test)]
mod scripted;

#[cfg(test)]
fn compiler_recipe() -> Recipe {
    Recipe::parse(include_str!("../../../recipes/hgl-compiler.toml")).unwrap()
}

#[cfg(test)]
mod tests {
    use super::{
        checkout_ids, local_origin_path, repo_from_url, repository_mismatch, resolve_origin,
        step_rejection_reason,
    };
    use crate::recipe::Recipe;
    use hgl_ai_proto::build::Platform;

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

    /// hgl-ai#2219: a local-path origin names another checkout, whose own origin names
    /// the repository; remote and scp-like URLs are not local paths.
    #[test]
    fn a_local_origin_resolves_through_its_checkout() {
        let mut origins = std::collections::BTreeMap::new();
        origins.insert(
            "/work/hgl-ai",
            "https://forge.example.test/owner/hgl-ai.git",
        );
        origins.insert("/work/hgl_core", "file:///work/hgl_core.git");
        origins.insert(
            "/work/self-hosted",
            "https://forge.example.test/owner/hgl-ai.git",
        );
        origins.insert("/work/review", "/work/hgl-ai");
        origins.insert("/work/file", "file:///work/self-hosted");
        origins.insert("/work/core-review", "/work/hgl_core");
        origins.insert("/work/plain", "/work/no-origin");
        origins.insert("/work/plain-relative", "../no-origin");
        let resolve = |dir: &str| origins.get(dir).map(|url| (*url).to_owned());
        assert_eq!(
            resolve_origin("/work/review", resolve).as_deref(),
            Some("hgl-ai")
        );
        assert_eq!(
            resolve_origin("/work/file", resolve).as_deref(),
            Some("hgl-ai")
        );
        assert_eq!(
            resolve_origin("/work/core-review", resolve).as_deref(),
            Some("hgl_core")
        );
        assert_eq!(
            resolve_origin("/work/plain", resolve).as_deref(),
            Some("no-origin")
        );
        assert_eq!(
            resolve_origin("/work/plain-relative", resolve).as_deref(),
            Some("no-origin")
        );
        assert_eq!(
            resolve_origin("/work/remote", |_| Some(
                "git@forge.example.test:owner/hgl-ai.git".into()
            ))
            .as_deref(),
            Some("hgl-ai")
        );
        assert_eq!(
            local_origin_path("../hgl-ai", "/work/seat/review").as_deref(),
            Some("/work/seat/review/../hgl-ai")
        );
        assert_eq!(
            local_origin_path("git@forge.example.test:owner/hgl-ai.git", "/work"),
            None
        );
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

        use hgl_ai_proto::build::{BuildStatus, StepStatus, TriggerSkip, VerdictValue};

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
        let verdict = VerdictValue::of(&dep.summary).unwrap();
        assert!(!verdict.full);
        assert_eq!(
            verdict.reason.as_deref(),
            Some("skipped: musl, package-check")
        );
    }
}
