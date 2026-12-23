//! `hgl-ai build`: recipes, runs here or on a builder of another platform, their status,
//! summaries, logs, and a debugging shell (docs/build.md).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use hgl_ai_build::driver::{self, Meta, Options, Trigger};
use hgl_ai_build::exec::local::Local;
use hgl_ai_build::exec::{Cancel, CargoPaths, Checkout, Executor, Prep, Workspace, ssh};
use hgl_ai_build::recipe::{Recipe, sdk_var};
use hgl_ai_build::{preflight, request, store, summary};
use hgl_ai_bus::Bus;
use hgl_ai_config::Config;
use hgl_ai_gh::builds::ahead;
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_proto::Seat;
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, COLD_BUILD_VERSION, Platform, StepStatus, Summary,
    TRIGGER_BUILD_VERSION, VerdictValue, VerdictWord, WORKTREE_BUILD_VERSION, check_build_id,
    new_build_id, reply_seat,
};
use hgl_ai_tree::Git;
use hgl_ai_tree::layout::{CLONES, INBOX, SALVAGE, SNAPSHOTS, parse_task_dir_name};

use super::note::{duration, read_bounded};
use super::{Ctx, EXIT_FAIL, EXIT_OK, NotReady};

#[cfg(test)]
mod base_tests;
mod cargo_home;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Run the recipe's steps here (or, with --platform, on a builder of that platform)
    /// and print the bounded summary. Exit 0 pass, 1 fail, 3 not run.
    Run(Box<RunArgs>),
    /// Where a build is: its steps so far, or its summary.
    Status {
        id: String,
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
    },
    /// Cancel a queued or running builder job on the hub.
    Cancel { id: String },
    /// Close an orphaned running or paused record on its owning host.
    Stop {
        #[arg(long, required = true)]
        stale: bool,
        id: String,
        /// Root containing this foreground build's logs, if custom.
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
    },
    /// Wait for a build to end and print its summary. Exit as `build run`.
    Wait {
        id: String,
        #[arg(long, value_name = "DUR", value_parser = duration)]
        timeout: Option<Duration>,
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
    },
    /// Recent runs kept on the hub, newest first.
    List {
        #[arg(long, value_parser = crate::cmd::repo_arg)]
        repo: Option<String>,
        /// Only failed and not-run builds.
        #[arg(long)]
        failed: bool,
        /// Show seven-day flake rates for each repository, platform and step.
        #[arg(long, conflicts_with_all = ["failed", "limit"])]
        flaky: bool,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Compare gate wall times with the preceding window and the 15-minute target.
    Speed {
        #[arg(long, default_value = "1h", value_name = "DUR", value_parser = duration)]
        since: Duration,
        /// Requeue an outstanding UTC hour after proving its sender stopped before dispatch.
        #[arg(
            long,
            value_name = "UTC-HOUR",
            requires = "confirmed_unsent",
            conflicts_with = "since"
        )]
        retry_report: Option<String>,
        /// Confirm that the outstanding POST cannot still reach or commit on the forge.
        #[arg(long, requires = "retry_report")]
        confirmed_unsent: bool,
    },
    /// Run the interim timer's build triage scan once.
    Watch {
        /// On first use, resume after the old timer's last build ID.
        #[arg(long)]
        after: Option<String>,
    },
    /// Print part of a local build's step log (default: the first step that did not pass),
    /// or of a report the summary names (`artifacts/<step>/<file>`).
    Log {
        id: String,
        /// A step (STEP@first before a retry), or a report path from the summary.
        step: Option<String>,
        /// A byte range of the log, START-END, as the summary gives it.
        #[arg(long, value_name = "START-END")]
        bytes: Option<String>,
        /// Mask credentials in a local excerpt before printing it.
        #[arg(long)]
        redact: bool,
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
    },
    /// An interactive shell in a fresh checkout on this host's builder of PLATFORM (a
    /// remote over ssh, for a proxy); the checkout is removed when the shell ends.
    Shell(ShellArgs),
    /// Show, edit, import or export a repository's recipe on the hub.
    Recipe(RecipeArgs),
    /// Compare the cold and warm verdicts of an exact change, asking for missing builds.
    /// Run nightly to detect a stale warm cache. Exit 0 match, 1 difference.
    Compare(CompareArgs),
    /// Show local verdicts in the coordinator's landing order (BUILD-15). With ahead
    /// enabled, a pull request outside the queue gets a reason and no build, except a
    /// head still ejected at a gate failure or a single open draft, which ask on main.
    /// Exit 0 all pass, 1 one failed or did not run, 3 still building or missing.
    Gate {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        #[arg(required_unless_present = "ahead", conflicts_with = "ahead")]
        pr: Option<u64>,
        /// Follow these PRs in queue order. With ahead disabled, project this order.
        #[arg(long, value_name = "PR[@HEAD]", num_args = 1..)]
        ahead: Vec<ahead::Target>,
        /// Wait until every verdict is judged or did not run.
        #[arg(long)]
        wait: bool,
        /// With --wait: give up after this long (the builds go on).
        #[arg(long, value_name = "DUR", value_parser = duration, default_value = "2h")]
        timeout: Duration,
    },
}

#[derive(Clone, Copy)]
enum Target {
    Auto,
    Platform(Platform),
}

impl std::str::FromStr for Target {
    type Err = hgl_ai_proto::ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            _ => s.parse().map(Self::Platform),
        }
    }
}

#[derive(clap::Args)]
struct RunArgs {
    /// The repository (default: the task's, or the checkout's origin).
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: Option<String>,
    /// Only these steps, in recipe order.
    #[arg(long, value_delimiter = ',', value_name = "STEP,...")]
    steps: Option<Vec<String>>,
    /// Use the least-loaded eligible builder (auto), or restrict to linux, macos or windows.
    #[arg(long)]
    platform: Option<Target>,
    /// With --platform: this builder (its label).
    #[arg(long, value_name = "LABEL", requires = "platform")]
    builder: Option<String>,
    /// The checkout (default: $HGL_AI_TASK_DIR/src, else the git top level here).
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Where build logs go (default: $HGL_AI_TASK_DIR/build-logs).
    #[arg(long, value_name = "DIR")]
    log_dir: Option<PathBuf>,
    /// The build directory steps see as $HGL_AI_BUILD_DIR (default: $HGL_AI_TASK_DIR/build).
    #[arg(long, value_name = "DIR")]
    build_dir: Option<PathBuf>,
    /// A recipe file in place of the hub's (a local run).
    #[arg(long, value_name = "FILE", conflicts_with = "platform")]
    recipe: Option<PathBuf>,
    /// Run at an exact imported recipe revision: the --steps named, or every step it has
    /// for the platform.
    #[arg(long, value_name = "REV", conflicts_with = "recipe")]
    recipe_rev: Option<u64>,
    /// With --platform: check out and build from scratch, preserving the warm slot.
    #[arg(long, requires = "platform")]
    cold: bool,
    /// Run every step, not stopping at the first failure.
    #[arg(long)]
    keep_going: bool,
    /// Keep this task build running if a newer commit replaces its PR head.
    #[arg(long)]
    measurement: bool,
    /// Print the build id and return; `build status|wait ID` follow it.
    #[arg(long)]
    detach: bool,
    /// Also send the receipt to this seat when the build ends.
    #[arg(long, value_name = "SEAT")]
    notify: Option<Seat>,
    /// With --platform: the commit to build (default: HEAD of the checkout).
    #[arg(long, value_name = "SHA")]
    head: Option<String>,
    /// With --platform: merge the head onto this branch or commit first. A pull request or a
    /// branch other than the default takes the default branch's head when none is given
    /// (printed as `base: main <sha> (defaulted)`); `none` builds with no base, every step.
    #[arg(long, value_name = "REF|none", requires = "platform")]
    base: Option<String>,
    /// For a local pull request merge checkout: the exact base commit to compare.
    #[arg(long, value_name = "SHA", conflicts_with = "platform")]
    pr_base: Option<String>,
    /// With --platform: the pull request, to fetch refs/pull/N/head.
    #[arg(long, value_name = "N", default_value_t = 0)]
    issue: u64,
    /// Give up waiting after this long (the build goes on).
    #[arg(long, value_name = "DUR", value_parser = duration)]
    timeout: Option<Duration>,
    /// The id of a detached run (set by --detach).
    #[arg(long, hide = true)]
    id: Option<String>,
}

#[derive(clap::Args)]
struct CompareArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    /// The pull request both verdicts belong to.
    pr: u64,
    /// The verdict name and platform (linux, macos, mac or windows).
    name: String,
    /// The exact head both builds judge.
    #[arg(long, value_name = "SHA")]
    head: String,
    /// The exact main commit both builds merge onto.
    #[arg(long, value_name = "SHA")]
    base: String,
    /// Send missing builds to this builder instead of choosing one.
    #[arg(long, value_name = "LABEL")]
    builder: Option<String>,
    /// Give up waiting after this long (the builds go on).
    #[arg(long, value_name = "DUR", value_parser = duration, default_value = "2h")]
    timeout: Duration,
}

#[derive(clap::Args)]
struct ShellArgs {
    #[arg(long)]
    platform: Platform,
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: Option<String>,
    /// The commit (default: HEAD of the checkout here).
    #[arg(long, value_name = "SHA")]
    head: Option<String>,
    #[arg(long, value_name = "REF")]
    base: Option<String>,
    #[arg(long, value_name = "N", default_value_t = 0)]
    issue: u64,
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,
}

#[derive(clap::Args)]
struct RecipeArgs {
    #[command(subcommand)]
    cmd: RecipeCmd,
}

#[derive(clap::Subcommand)]
enum RecipeCmd {
    /// Print the recipe (the latest, or revision N).
    Show {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: Option<String>,
        #[arg(long, value_name = "N")]
        rev: Option<u64>,
    },
    /// Edit the recipe in $EDITOR; it is stored when it validates.
    Edit {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: Option<String>,
        /// Activate even when a live builder cannot read the recipe fields.
        #[arg(long)]
        allow_old_readers: bool,
    },
    /// Store FILE as the recipe of the repository it names.
    Import {
        #[arg(required_unless_present = "pr")]
        file: Option<PathBuf>,
        /// Stage an explicit review revision. In a seat turn, FILE must match the current PR head.
        #[arg(long)]
        review: bool,
        /// Activate even when a live builder does not report a tool a step needs.
        #[arg(long, conflicts_with = "review")]
        allow_missing: bool,
        /// Activate even when a live builder cannot read the recipe fields.
        #[arg(long, conflicts_with = "review")]
        allow_old_readers: bool,
        #[arg(long, value_parser = crate::cmd::repo_arg)]
        repo: Option<String>,
        /// Stage pull request N's `recipes/<repo>.toml` from the forge instead of FILE: a
        /// review revision only, no checkout needed (hgl-ai#1550).
        #[arg(long, value_name = "N", conflicts_with = "file", requires_all = ["review", "repo", "head"])]
        pr: Option<u64>,
        /// The repository containing PR N (defaults to --repo).
        #[arg(long, value_parser = crate::cmd::repo_arg, requires = "pr")]
        source_repo: Option<String>,
        /// The full commit of pull request N to read the recipe at.
        #[arg(long, value_name = "SHA", requires = "pr")]
        head: Option<String>,
        /// The seat recorded on a direct review import (default `HGL_AI_SEAT`).
        #[arg(long, value_name = "SEAT", requires = "review")]
        imported_by: Option<String>,
    },
    /// Write the recipe to standard output or FILE.
    Export {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: Option<String>,
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// The revisions kept.
    History {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: Option<String>,
    },
    /// Activate changed recipes from a merged commit on `main`.
    Activate {
        #[arg(value_parser = crate::cmd::repo_arg)]
        source_repo: String,
        merge_sha: String,
        /// Activate even when a live builder does not report a tool a step needs.
        #[arg(long)]
        allow_missing: bool,
        /// Activate even when a live builder cannot read the recipe fields.
        #[arg(long)]
        allow_old_readers: bool,
    },
    /// Check active hub recipes against `recipes/<repo>.toml` on `main`; with `--tracked`,
    /// list the files of a checkout that no step's `paths` and no `inert` pattern names.
    Check {
        #[arg(value_parser = crate::cmd::repo_arg, conflicts_with = "tracked")]
        repo: Option<String>,
        /// The checkout whose tracked files to list (no hub needed); needs `--recipe`.
        #[arg(long, value_name = "DIR", requires = "recipe")]
        tracked: Option<PathBuf>,
        /// The recipe file the tracked files are read against.
        #[arg(long, value_name = "FILE", requires = "tracked")]
        recipe: Option<PathBuf>,
        /// Fail when a tracked file is named by no step and no `inert` pattern.
        #[arg(long, requires = "tracked")]
        strict: bool,
    },
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Run(mut a) => {
            route_pushed_build(&mut a, in_turn())?;
            if a.platform.is_some() {
                run_remote(ctx, *a).await
            } else if worktree_enabled(ctx)? {
                run_worktree(ctx, *a).await
            } else {
                run_local(ctx, *a).await
            }
        }
        Cmd::Status { id, log_dir } => status(ctx, &id, log_dir).await,
        Cmd::Cancel { id } => {
            check_build_id(&id)?;
            let (cfg, bus) = connect(ctx).await?;
            let caller = sender(&cfg)?;
            let reason = format!("cancelled by {caller}");
            let landing = Landing {
                // An invalid controller setting must not block a requester's own cancel.
                controller: cfg.controller().ok(),
                coord: bus.coord_seat().cloned(),
            };
            let run = store::cancel(&bus, &id, Some(&reason), |s| {
                may_cancel(bus.credential_role(), &caller, s.requester.as_deref())
                    || landing.may_cancel(&caller, s.requester.as_deref())
            })
            .await?;
            print_summary(ctx, &run);
            Ok(EXIT_OK)
        }
        Cmd::Stop { id, log_dir, .. } => {
            let (cfg, bus) = connect(ctx).await?;
            let run = hgl_ai_build::orphan::stop_stale(&bus, &cfg, &id, log_dir.as_deref()).await?;
            print_summary(ctx, &run);
            Ok(EXIT_OK)
        }
        Cmd::Wait {
            id,
            timeout,
            log_dir,
        } => wait(ctx, &id, timeout, log_dir).await,
        Cmd::List {
            repo,
            failed,
            flaky,
            limit,
        } => {
            if flaky {
                list_flakes(ctx, repo.as_deref()).await
            } else {
                list(ctx, repo, failed, limit).await
            }
        }
        Cmd::Watch { after } => {
            if let Some(id) = &after {
                check_build_id(id)?;
            }
            let (cfg, bus) = connect(ctx).await?;
            let settings = hgl_ai_gh::Settings::from_config(&cfg)?;
            let gh = super::gh::configured_gh(&cfg, GhLaunch::Unattended)?;
            hgl_ai_gh::buildwatch::run(&gh, &settings, &bus, after.as_deref())
                .await
                .map_err(super::gh::lift)?;
            Ok(EXIT_OK)
        }
        Cmd::Speed {
            retry_report: Some(end),
            confirmed_unsent,
            ..
        } => {
            anyhow::ensure!(
                confirmed_unsent,
                "gate-speed retry requires --confirmed-unsent"
            );
            let (cfg, bus) = connect(ctx).await?;
            let settings = hgl_ai_gh::Settings::from_config(&cfg)?;
            hgl_ai_gh::coord::retry_gate_speed_report(&bus, &settings, &end)
                .await
                .map_err(super::gh::lift)?;
            Ok(EXIT_OK)
        }
        Cmd::Speed { since, .. } => {
            let now = chrono::Utc::now();
            let windows =
                hgl_ai_gh::build_speed::Windows::new(now, since).map_err(super::gh::lift)?;
            let (cfg, bus) = connect(ctx).await?;
            let report = hgl_ai_gh::build_speed::read(&bus, windows, now, &cfg.github.release.repo)
                .await
                .map_err(super::gh::lift)?;
            if ctx.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                print!("{}", report.markdown());
            }
            Ok(EXIT_OK)
        }
        Cmd::Log {
            id,
            step,
            bytes,
            redact,
            log_dir,
        } => log(ctx, &id, step, bytes, redact, log_dir).await,
        Cmd::Shell(a) => shell(ctx, a).await,
        Cmd::Recipe(a) => recipe(ctx, a).await,
        Cmd::Compare(a) => compare(ctx, a).await,
        Cmd::Gate {
            repo,
            pr,
            ahead,
            wait,
            timeout,
        } => gate(ctx, &repo, pr, &ahead, wait, timeout).await,
    }
}

fn task_dir() -> Option<PathBuf> {
    std::env::var_os("HGL_AI_TASK_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let o = Git::default().output(dir, args).ok()?;
    o.ok.then(|| {
        let out = o.stdout.strip_suffix('\n').unwrap_or(&o.stdout);
        let out = if cfg!(windows) {
            out.strip_suffix('\r').unwrap_or(out)
        } else {
            out
        };
        out.to_owned()
    })
}

/// Raw Git stdout for the shared identity resolver, which strips the delimiter once.
fn git_raw_out(dir: &str, args: &[&str]) -> Option<String> {
    let o = Git::default().output(Path::new(dir), args).ok()?;
    o.ok.then_some(o.stdout)
}

fn initialize_task_submodules(src: &Path) -> anyhow::Result<()> {
    if !src.join(".gitmodules").is_file() {
        return Ok(());
    }
    let git = Git::default();
    let status = git
        .output(src, ["submodule", "status", "--recursive"])
        .context("inspecting task checkout submodules")?;
    if !status.ok {
        bail!(
            "inspecting task checkout submodules: {}",
            hgl_ai_proto::redact::single_line(status.stderr.trim(), 384)
        );
    }
    if !status.stdout.lines().any(|line| line.starts_with('-')) {
        return Ok(());
    }
    let updated = git
        .output(
            src,
            ["submodule", "update", "--init", "--recursive", "--quiet"],
        )
        .context("initializing task checkout submodules")?;
    if !updated.ok {
        bail!(
            "initializing task checkout submodules: {}",
            hgl_ai_proto::redact::single_line(updated.stderr.trim(), 384)
        );
    }
    Ok(())
}

fn local_trigger(base: Option<String>, clean: bool, named: bool) -> Trigger {
    let event = std::env::var("GITHUB_EVENT_NAME").ok();
    let git_ref = std::env::var("GITHUB_REF").ok();
    // Hosted jobs use --steps to partition the recipe across CI workers.
    if named && base.is_none() && event.is_none() && git_ref.is_none() {
        return Trigger::Manual;
    }
    if git_ref.is_some_and(|r| r.starts_with("refs/tags/")) {
        return Trigger::ReleaseTag;
    }
    match event.as_deref() {
        Some("workflow_dispatch") => Trigger::WorkflowDispatch,
        Some("schedule") => Trigger::Nightly,
        Some("pull_request") => Trigger::PullRequest {
            base: base.filter(|_| clean),
            full: false,
        },
        None if base.is_some() => Trigger::PullRequest {
            base: base.filter(|_| clean),
            full: false,
        },
        _ => Trigger::Full,
    }
}

/// The checkout: --dir, the task's `src/`, the git top level here, or here.
fn source_dir(arg: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let d = match arg {
        Some(d) => d,
        None => match task_dir().map(|t| t.join("src")).filter(|s| s.is_dir()) {
            Some(s) => s,
            None => {
                let here = std::env::current_dir()?;
                git_out(&here, &["rev-parse", "--show-toplevel"])
                    .map(PathBuf::from)
                    .unwrap_or(here)
            }
        },
    };
    std::path::absolute(&d).with_context(|| format!("{}", d.display()))
}

/// Resolve the repository of a directory in a checkout through local-path origins.
fn resolved_repo_with(
    src: &Path,
    git: &impl Fn(&str, &[&str]) -> Option<String>,
) -> Option<String> {
    driver::repo_at(&src.to_string_lossy(), git)
}

fn repo_name_with(
    arg: Option<String>,
    task_repo: Option<String>,
    src: &Path,
    git: &impl Fn(&str, &[&str]) -> Option<String>,
) -> anyhow::Result<String> {
    if let Some(r) = arg {
        return Ok(r);
    }
    if let Some(r) = task_repo {
        return Ok(r);
    }
    if let Some(r) = resolved_repo_with(src, git) {
        return Ok(r);
    }
    bail!("name the repository: hgl-ai build run REPO")
}

/// The repository: given, the task's, or the resolved checkout origin.
pub(super) fn repo_name(arg: Option<String>, src: &Path) -> anyhow::Result<String> {
    let task_repo = if arg.is_none() {
        task_dir()
            .and_then(|t| hgl_ai_tree::read_task(&t).ok())
            .map(|f| f.repo)
    } else {
        None
    };
    repo_name_with(arg, task_repo, src, &|dir, args| git_raw_out(dir, args))
}

fn host_label(cfg: Option<&Config>) -> String {
    cfg.map(|c| c.host.clone())
        .unwrap_or_else(|| "local".into())
}

fn data_dir(cfg: Option<&Config>) -> PathBuf {
    match cfg {
        Some(c) => c.data_dir().unwrap_or_else(|_| PathBuf::from(".")),
        None => Config::new("local")
            .data_dir()
            .unwrap_or_else(|_| PathBuf::from(".")),
    }
}

fn log_root(arg: Option<PathBuf>, cfg: Option<&Config>) -> PathBuf {
    let r = arg
        .or_else(|| task_dir().map(|t| t.join("build-logs")))
        .unwrap_or_else(|| data_dir(cfg).join("build-logs"));
    std::path::absolute(&r).unwrap_or(r)
}

/// The local executor root for foreground `build run` (hgl-ai#1963):
/// - Inside a task turn (`HGL_AI_TASK_DIR`), keep local builder state (such as
///   verified `[[source]]` archives) inside the task directory rather than the
///   host builder's `<work_root>/builder`, which Seatbelt and seat sandboxes
///   deny writing.
/// - Inside a Seatbelt sandbox without `HGL_AI_TASK_DIR`, fall back to a
///   directory under the writable build directory.
/// - Outside a task and unconfined, keep `<work_root>/builder`.
fn local_builder_root(
    task: Option<&Path>,
    build: &Path,
    cfg: Option<&Config>,
    confined: bool,
) -> PathBuf {
    if let Some(task) = task {
        let dir = task.join("builder");
        return std::path::absolute(&dir).unwrap_or(dir);
    }
    if confined {
        return build.join("hgl-ai-builder");
    }
    let work_root = cfg
        .and_then(|c| c.work_root().ok())
        .unwrap_or_else(|| data_dir(None).join("work"));
    work_root.join("builder")
}

fn requester(cfg: Option<&Config>) -> String {
    std::env::var("HGL_AI_SEAT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| host_label(cfg))
}

fn may_cancel(role: Option<&str>, caller: &Seat, requester: Option<&str>) -> bool {
    use hgl_ai_install::users::Role;
    requester == Some(caller.as_str())
        || matches!(
            role.and_then(|name| name.parse::<Role>().ok()),
            Some(Role::Controller | Role::Console)
        )
}

/// The seats that run the landing queue may also cancel the coordinator's
/// own gate builds (`hub, ahead`, `hub, at Ready`, hgl-ai#2617). The coordinator
/// asks again for any verdict it still needs.
struct Landing {
    controller: Option<Seat>,
    coord: Option<Seat>,
}

impl Landing {
    fn may_cancel(&self, caller: &Seat, requester: Option<&str>) -> bool {
        let landing = self.controller.as_ref() == Some(caller) || caller.as_str() == "operator";
        let hub = |coord: &Seat| {
            requester.is_some_and(|r| {
                r == coord.as_str()
                    || r.strip_prefix(coord.as_str())
                        .is_some_and(|tag| tag.starts_with(", "))
            })
        };
        landing && self.coord.as_ref().is_some_and(hub)
    }
}

fn sender(cfg: &Config) -> anyhow::Result<Seat> {
    let s = std::env::var("HGL_AI_SEAT").unwrap_or_default();
    Ok(Seat::new(if s.is_empty() { cfg.host.clone() } else { s })?)
}

/// The steps a run selects: those named, or for a pinned revision with none named, every
/// step the revision has for `platform`, in recipe order (hgl-ai#1550). A tree-less run of
/// a staged review revision so needs no step list from its caller.
fn revision_steps(
    steps: Option<Vec<String>>,
    rev: Option<u64>,
    recipe: &Recipe,
    platform: Option<Platform>,
) -> anyhow::Result<Option<Vec<String>>> {
    let Some(rev) = rev.filter(|_| steps.is_none()) else {
        return Ok(steps);
    };
    let platform = platform.context("this host has no build platform; name the --steps")?;
    let names: Vec<String> = recipe
        .steps
        .iter()
        .filter(|step| step.applies(platform))
        .map(|step| step.name.clone())
        .collect();
    anyhow::ensure!(
        !names.is_empty(),
        "recipe revision {rev} has no step for {platform}"
    );
    Ok(Some(names))
}

/// The seat recorded on a review import: `--imported-by`, else `HGL_AI_SEAT`, which an
/// operator sets by hand and the bridge sets to a turn's seat. Inside a bridge turn
/// (`turn`) a named seat is refused on every path: the turn's seat is recorded
/// (hgl-ai#1550, r13). The landing helper's own run has no turn and takes it.
fn review_importer(named: Option<&str>, turn: bool) -> anyhow::Result<Seat> {
    anyhow::ensure!(
        named.is_none() || !turn,
        "the bridge records the turn's seat; drop --imported-by"
    );
    if let Some(name) = named {
        return Seat::new(name)
            .map_err(|_| anyhow::anyhow!("--imported-by is not a valid seat name"));
    }
    let s = std::env::var("HGL_AI_SEAT").unwrap_or_default();
    if s.is_empty() {
        bail!("a review import records its seat: set HGL_AI_SEAT to the importing seat");
    }
    Seat::new(s).map_err(|_| anyhow::anyhow!("HGL_AI_SEAT is not a valid seat name"))
}

/// Stage pull request `pr`'s recipe at `head` as a review revision (hgl-ai#1550). A seat
/// credential cannot write review revisions, so a seat (the controller's tree-less turn
/// included) hands the request to the lander helper when `landing_via_sudo` is set; the
/// helper's own run, or a controller, lander or admin credential, reads the forge and
/// stores it directly.
async fn import_pr_review(
    cfg: &Config,
    bus: &Bus,
    request: &hgl_ai_gh::review_recipe::PrRecipe,
    imported_by: Option<&str>,
) -> anyhow::Result<i32> {
    let hgl_ai_gh::review_recipe::PrRecipe { repo, pr, head, .. } = request;
    anyhow::ensure!(
        hgl_ai_proto::check_head(head).is_ok(),
        "--head must be the full 40-character commit ID"
    );
    let turn = in_turn();
    let seat = review_importer(imported_by, turn)?;
    if bus.credential_role() == Some("seat") {
        anyhow::ensure!(
            cfg.github.landing_via_sudo,
            "a seat credential cannot stage a review recipe: set [github] landing_via_sudo so \
             the lander helper stages it, or use a controller, lander or admin hub credential"
        );
        // Codex may see unmapped owners and cannot run sudo. Let the bridge
        // check the host path and stamp its own seat. Never retry a refusal.
        if turn && seat == cfg.controller()? {
            let (endpoint, token) = review_endpoint()?;
            let revision =
                hgl_ai_bridge::note_send::submit_pr_review(&endpoint, &token, request.clone())
                    .await
                    .map_err(anyhow::Error::msg)?;
            println!("review-recipe.{repo} revision {revision} (#{pr} at {head})");
            return Ok(EXIT_OK);
        }
        let lander = hgl_ai_config::install::InstallProfile::load()?.lander_user;
        let mut cmd = super::gh::review_recipe_helper(&lander, request, &seat);
        let status = cmd.status().await.context("running the landing helper")?;
        return Ok(status.code().unwrap_or(1));
    }
    let source_cfg = super::doctor::recipe_source_config()?;
    let source_cfg = source_cfg.as_ref().unwrap_or(cfg);
    anyhow::ensure!(
        source_cfg.github.repos.iter().any(|r| r == repo),
        "expected a configured repository: {repo}"
    );
    let source_repo = request.source_repo();
    let (settings, gh) = super::doctor::recipe_source_client(source_cfg, source_repo)?;
    let forge = hgl_ai_gh::forge::for_repo(&gh, &settings, source_repo).map_err(super::gh::lift)?;
    let imported = hgl_ai_gh::review_recipe::stage_pr(
        &forge,
        settings.owner_for(source_repo),
        bus,
        &seat,
        request,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    println!(
        "review-recipe.{} revision {} (#{pr} at {head})",
        imported.repo, imported.revision
    );
    Ok(EXIT_OK)
}

fn review_endpoint() -> anyhow::Result<(String, String)> {
    use hgl_ai_bridge::note_send;

    let endpoint = std::env::var(note_send::ENDPOINT_ENV)
        .context("review recipe imports need the bridge's turn endpoint")?;
    let token = std::env::var(note_send::TOKEN_ENV)
        .context("review recipe imports need the bridge's turn token")?;
    Ok((endpoint, token))
}

async fn import_turn_review(text: &str, repo: Option<String>) -> anyhow::Result<(String, u64)> {
    use hgl_ai_bridge::note_send::{self, ReviewRecipe};
    use sha2::{Digest, Sha256};

    let (endpoint, token) = review_endpoint()?;
    let checkout = task_dir()
        .context("review recipe imports need a task checkout")?
        .join("src");
    let head = Git::default()
        .run(&checkout, ["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_owned();
    let imported = note_send::submit_review(
        &endpoint,
        &token,
        ReviewRecipe {
            head,
            digest: hex::encode(Sha256::digest(text.as_bytes())),
            repo,
        },
    )
    .await
    .map_err(anyhow::Error::msg)?;
    Ok((imported.repo, imported.revision))
}

async fn connect(ctx: &Ctx) -> anyhow::Result<(Config, Bus)> {
    let cfg = ctx.load_config()?;
    let bus = Bus::connect(&cfg).await?;
    Ok((cfg, bus))
}

fn worktree_enabled(ctx: &Ctx) -> anyhow::Result<bool> {
    if !ctx.config_path()?.try_exists()? {
        return Ok(false);
    }
    Ok(ctx.load_config()?.builder.worktree)
}

fn in_turn() -> bool {
    std::env::var_os("HGL_AI_TURN").is_some_and(|v| !v.is_empty())
}

fn print_summary(ctx: &Ctx, s: &Summary) {
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(s).unwrap_or_default());
    } else {
        // A running build's record stands still between steps; its time does not.
        let mut s = s.clone();
        s.wall_ms = s.wall_ms_at(chrono::Utc::now());
        print!("{}", summary::render(&s));
    }
}

const TERM_SIGNAL: u32 = 1 << libc::SIGTERM;
const INT_SIGNAL: u32 = 1 << libc::SIGINT;
const TURN_SIGNALS: u32 = TERM_SIGNAL | INT_SIGNAL;
const TURN_TERM_WAIT: Duration = Duration::from_millis(250);

#[derive(Default)]
struct TurnSignal {
    pending: Arc<AtomicU32>,
    term_wait: Duration,
    active: Option<String>,
    interrupted: HashSet<String>,
    failed_tests: HashSet<String>,
    tests_failed: u64,
}

impl TurnSignal {
    fn progress(&mut self, s: &Summary) -> bool {
        let Some(step) = s.steps.last() else {
            return false;
        };
        if step.status == StepStatus::Running {
            self.active = Some(step.name.clone());
            return self.record_pending_signal(TURN_SIGNALS);
        }
        let mut signalled = self.record_pending_signal(TURN_SIGNALS);
        let failed_tests = s.tests.failed > self.tests_failed;
        if failed_tests {
            self.failed_tests.insert(step.name.clone());
        }
        // The child can die before the OS runs our handler. Keep this step active
        // briefly for matching evidence, since a command can also exit 143 on its own.
        // A recorded reason must not hide the evidence: the macOS seatbelt runner
        // records a diagnostic for every non-zero exit, including a turn kill.
        if !self.term_wait.is_zero()
            && step.status == StepStatus::Fail
            && step.exit == Some(128 + libc::SIGTERM)
            && step.limit.is_none()
            && step.errors == 0
            && !failed_tests
            && !self.interrupted.contains(&step.name)
        {
            self.wait_for_pending_term();
            signalled |= self.record_pending_signal(TERM_SIGNAL);
        }
        self.tests_failed = s.tests.failed;
        self.active = None;
        signalled
    }

    fn wait_for_pending_term(&self) {
        let until = Instant::now() + self.term_wait;
        // The driver holds the attribution lock here, but the OS handler only sets bits.
        while self.pending.load(Ordering::SeqCst) & TERM_SIGNAL == 0 {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }

    fn record_pending_signal(&mut self, matching: u32) -> bool {
        let received = self.pending.swap(0, Ordering::SeqCst);
        if received & matching != 0
            && let Some(step) = &self.active
        {
            self.interrupted.insert(step.clone());
        }
        received != 0
    }
}

struct TurnSignalHooks(Vec<signal_hook_registry::SigId>);

impl Drop for TurnSignalHooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            signal_hook_registry::unregister(hook);
        }
    }
}

/// Cancel on either signal, and keep listening after SIGINT for the turn's SIGTERM.
fn cancel_on_signal(
    cancel: Cancel,
    term_wait: Duration,
) -> std::io::Result<Arc<Mutex<TurnSignal>>> {
    use tokio::signal::unix::{SignalKind, signal};
    let signals = TurnSignal {
        term_wait,
        ..TurnSignal::default()
    };
    // Register before Tokio so the flag is set before its handler wakes the reactor.
    let mut hooks = TurnSignalHooks(Vec::new());
    for sig in [libc::SIGTERM, libc::SIGINT] {
        let pending = signals.pending.clone();
        // SAFETY: the handler only performs a lock-free atomic operation.
        hooks.0.push(unsafe {
            signal_hook_registry::register(sig, move || {
                pending.fetch_or(1 << sig, Ordering::SeqCst);
            })?
        });
    }
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let state = Arc::new(Mutex::new(signals));
    let seen = state.clone();
    tokio::spawn(async move {
        let _hooks = hooks;
        loop {
            tokio::select! {
                _ = interrupt.recv() => {},
                _ = term.recv() => {},
            }
            seen.lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_pending_signal(TURN_SIGNALS);
            cancel.cancel();
        }
    });
    Ok(state)
}

fn mark_turn_interruption(s: &mut Summary, state: &TurnSignal) {
    for step in &mut s.steps {
        if !state.interrupted.contains(&step.name) {
            continue;
        }
        let failed = step.errors > 0 || state.failed_tests.contains(&step.name);
        if failed && step.status == StepStatus::Stopped {
            step.status = StepStatus::Fail;
        } else if !failed
            && step.status == StepStatus::Fail
            && matches!(step.exit, Some(130 | 143))
            && step.limit.is_none()
        {
            step.status = StepStatus::Stopped;
            step.reason = Some("turn ended".into());
        }
    }
    s.status = summary::overall(&s.steps);
    if s.status == BuildStatus::Stopped {
        s.reason = Some("turn ended".into());
    }
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

/// `<run_dir>/pid`, written whole (a reader never sees it half written).
fn write_pid(run_dir: &Path, pid: u32) -> std::io::Result<()> {
    let tmp = run_dir.join(format!("pid.{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{pid}\n"))?;
    std::fs::rename(&tmp, run_dir.join("pid"))
}

/// Start this same command again in the background, detached, with `--id`.
fn detach(id: &str, run_dir: &Path, log_root: &Path) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    std::fs::create_dir_all(run_dir)?;
    let mut args: Vec<std::ffi::OsString> = std::env::args_os()
        .skip(1)
        .filter(|a| a != "--detach")
        .collect();
    args.push("--id".into());
    args.push(id.into());
    if !args
        .iter()
        .any(|a| a == "--log-dir" || a.to_string_lossy().starts_with("--log-dir="))
    {
        args.push("--log-dir".into());
        args.push(log_root.into());
    }
    let out = std::fs::File::create(run_dir.join("run.out"))?;
    let err = out.try_clone()?;
    let mut c = std::process::Command::new(std::env::current_exe()?);
    c.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    // SAFETY: setsid is async-signal-safe; the child leaves this session.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = c.spawn().context("starting the detached build")?;
    write_pid(run_dir, child.id())?;
    Ok(())
}

const ADVISORY_DRIFT_TIMEOUT: Duration = Duration::from_secs(3);

/// Best-effort advisory check for active-hub-recipe `build run` invocations: warns on
/// stderr if the active hub recipe differs from `main`, and fails open silently on any
/// missing forge config/credentials, unreachable forge, timeout, or error.
async fn warn_if_recipe_drifted(cfg: &Config, repo: &str, revision: u64, content: &[u8]) {
    let _ = tokio::time::timeout(
        ADVISORY_DRIFT_TIMEOUT,
        warn_if_recipe_drifted_with(
            cfg,
            repo,
            revision,
            content,
            &super::doctor::PortFiles::new(),
        ),
    )
    .await;
}

async fn advisory_drift_warning(
    cfg: &Config,
    repo: &str,
    revision: u64,
    content: &[u8],
    files: &dyn hgl_ai_install::doctor::ForgeFiles,
) -> Option<String> {
    let active = hgl_ai_install::hub::ActiveRecipe {
        repo: repo.to_string(),
        content: content.to_vec(),
        revision,
    };
    let check = hgl_ai_install::doctor::check_active_recipe(cfg, &active, files).await;
    (check.status == hgl_ai_install::doctor::RecipeStatus::Different)
        .then(|| format!("hgl-ai: warning: {}", check.detail))
}

async fn warn_if_recipe_drifted_with(
    cfg: &Config,
    repo: &str,
    revision: u64,
    content: &[u8],
    files: &dyn hgl_ai_install::doctor::ForgeFiles,
) {
    if let Some(warning) = advisory_drift_warning(cfg, repo, revision, content, files).await {
        eprintln!("{warning}");
    }
}

async fn run_local(ctx: &Ctx, a: RunArgs) -> anyhow::Result<i32> {
    // A local build runs its steps through CapCommand in this process (hgl-ai#1157).
    super::raise_nofile("build");
    // The bridge ends a turn with every process of its slice and every process that
    // carries its marker: a build detached here would end with the turn.
    let in_turn = in_turn();
    if a.detach && a.id.is_none() && in_turn {
        let p = Platform::current().map_or("linux", Platform::as_str);
        return Err(NotReady(format!(
            "a build detached inside an agent turn ends with the turn; hand it to this \
             host's builder, which outlives the turn: `hgl-ai build run --platform {p}` \
             (its receipt starts your next turn with the summary), or run it without --detach"
        ))
        .into());
    }
    let config_guard = ctx
        .config_path()?
        .try_exists()?
        .then(|| super::client::relabel::guard_client(ctx))
        .transpose()?;
    let cfg = if config_guard.is_some() {
        Some(ctx.load_config()?)
    } else {
        None
    };
    if let Some(cfg) = &cfg {
        super::client::require_legacy_mode(cfg)?;
    }
    let src = source_dir(a.dir.clone())?.canonicalize()?;
    let repo = repo_name(a.repo.clone(), &src)?;
    let id = match &a.id {
        Some(i) => {
            check_build_id(i)?;
            i.clone()
        }
        None => new_build_id(),
    };
    let root = log_root(a.log_dir.clone(), cfg.as_ref());
    let run_dir = std::path::absolute(root.join(&id))?;
    // The recipe: a file, or the hub's.
    let mut bus = None;
    if let Some(c) = &cfg {
        match Bus::connect(c).await {
            Ok(b) => bus = Some(b),
            Err(e) if a.recipe.is_some() => {
                eprintln!("hgl-ai: {e}; the summary is not kept on the hub")
            }
            Err(e) => return Err(e.into()),
        }
    }
    let (recipe, rev, active_bytes) = match &a.recipe {
        Some(f) => {
            let text = std::fs::read_to_string(f).with_context(|| format!("{}", f.display()))?;
            (Recipe::parse(&text)?, None, None)
        }
        None => {
            let Some(b) = &bus else {
                bail!("no configuration to reach the hub; give --recipe FILE");
            };
            match store::recipe_get(b, &repo, a.recipe_rev).await? {
                Some(s) => (s.recipe, Some(s.revision), Some(s.text.into_bytes())),
                None => {
                    return Err(NotReady(store::missing_recipe(&repo, a.recipe_rev)).into());
                }
            }
        }
    };
    if a.recipe.is_none()
        && a.recipe_rev.is_none()
        && a.id.is_none()
        && let (Some(c), Some(rev), Some(bytes)) = (&cfg, rev, active_bytes.as_deref())
    {
        warn_if_recipe_drifted(c, &repo, rev, bytes).await;
    }
    let head = git_out(&src, &["rev-parse", "--verify", "HEAD^{commit}"]);
    if a.recipe_rev.is_some() && head.is_none() {
        return Err(NotReady("a review build needs a checkout commit".into()).into());
    }
    if a.detach {
        detach(&id, &run_dir, &root)?;
        if ctx.json {
            println!("{}", serde_json::json!({ "id": id, "log_dir": run_dir }));
        } else {
            println!("{id}");
            eprintln!("detached; `hgl-ai build wait {id}` prints the summary");
        }
        return Ok(EXIT_OK);
    }
    let role = std::env::var("HGL_AI_ROLE").ok();
    if holds_turn_applies(in_turn, role.as_deref(), &a)
        && let (Some(c), Some(b)) = (&cfg, &bus)
    {
        // hgl-ai#1797: tell the seat the build holds its turn; it still runs.
        let builders = b.builders().await.unwrap_or_default();
        if let Some(line) = holds_turn_line(&builders, &c.host) {
            eprintln!("{line}");
        }
    }
    std::fs::create_dir_all(&run_dir)?;
    let foreground = if let Some(config) = cfg.as_ref().filter(|_| bus.is_some()) {
        use hgl_ai_build::orphan::{ForegroundRegistrationError, ForegroundRun};
        let task =
            task_dir().filter(|_| std::env::var_os("HGL_AI_SEAT").is_some_and(|s| !s.is_empty()));
        let registered = match task {
            Some(tree) => ForegroundRun::register_in_tree(&tree, &id),
            None => ForegroundRun::register(config, &id),
        };
        match registered {
            Ok(run) => Some(Arc::new(run)),
            Err(e @ ForegroundRegistrationError::Busy) => return Err(e.into()),
            Err(e) => {
                eprintln!("hgl-ai: build {id} cannot publish live progress: {e}");
                None
            }
        }
    } else {
        None
    };
    write_pid(&run_dir, std::process::id())?;

    let status = git_out(
        &src,
        &[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    );
    // A failed status check cannot establish that HEAD describes the sources.
    let dirty = head.is_some() && status.as_deref() != Some("");
    let task = task_dir();
    if task.is_some() && head.is_some() {
        initialize_task_submodules(&src)?;
    }
    let build = a
        .build_dir
        .clone()
        .or_else(|| task.as_ref().map(|t| t.join("build")))
        .unwrap_or_else(|| data_dir(cfg.as_ref()).join("build-cache").join(&repo));
    std::fs::create_dir_all(&build)?;
    let build = std::path::absolute(&build).unwrap_or(build);
    let tmp = run_dir.join("tmp");
    std::fs::create_dir_all(&tmp)?;
    let ws = Workspace {
        src: src.display().to_string(),
        build: build.display().to_string(),
        tmp: tmp.display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let confined = hgl_ai_seatbelt::probe::is_confined().unwrap_or(false);
    let exec = Local::new(
        local_builder_root(task.as_deref(), &build, cfg.as_ref(), confined),
        cfg.as_ref()
            .map(|c| c.builder.sdk.clone())
            .unwrap_or_default(),
        Git::default(),
    )
    .proxy_port(
        cfg.as_ref()
            .map(|c| &c.egress)
            .unwrap_or(&hgl_ai_config::network::DEFAULTS.egress)
            .proxy_port,
    );
    let meta = Meta {
        builder_job: false,
        id: id.clone(),
        repo: repo.clone(),
        head,
        base: None,
        base_sha: None,
        dirty,
        host: host_label(cfg.as_ref()),
        proxy: None,
        requester: Some(requester(cfg.as_ref())),
        issue: (a.issue > 0).then_some(a.issue),
        recipe_rev: rev,
        slot: None,
        worktree: false,
        reoffered_from: None,
        queued_ms: None,
    };
    let cargo = if let Some(task) = task {
        let home = cargo_home::prepare(&task, &src).context("preparing the task Cargo home")?;
        Some(CargoPaths::Task { home })
    } else {
        None
    };
    let opts = Options {
        sdk_authority: Default::default(),
        cxx_origin: None,
        admission: None,
        only: revision_steps(a.steps.clone(), a.recipe_rev, &recipe, Platform::current())?,
        keep_going: a.keep_going,
        trigger: if a.recipe_rev.is_some() {
            if a.steps.is_some() {
                Trigger::Manual
            } else {
                Trigger::Full
            }
        } else {
            local_trigger(a.pr_base, status.as_deref() == Some(""), a.steps.is_some())
        },
        gate: false,
        gate_rerun: false,
        env: driver::build_env(&id, &ws),
        git_urls: driver::git_urls(&recipe, |repo| match &cfg {
            Some(cfg) => super::builder::configured_clone_url(cfg, repo),
            None => hgl_ai_config::Github::default().clone_url_for(repo),
        }),
        cargo,
        log_dir: run_dir.clone(),
    };
    let cancel = Cancel::default();
    let term_wait = if in_turn {
        TURN_TERM_WAIT
    } else {
        Duration::ZERO
    };
    let signal_state =
        cancel_on_signal(cancel.clone(), term_wait).context("setting up build signal handlers")?;
    let bus = bus.map(Arc::new);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Summary>();
    let fwd = {
        let (bus, dir, foreground) = (
            bus.clone().filter(|_| foreground.is_some()),
            run_dir.clone(),
            foreground.clone(),
        );
        tokio::spawn(async move {
            let mut warned = false;
            let mut recorded = false;
            while let Some(s) = rx.recv().await {
                let _ = store::write_status(&dir, &s);
                if !recorded && let Some(run) = &foreground {
                    match run.record_start(&s) {
                        Ok(()) => recorded = true,
                        Err(e) => {
                            tracing::warn!("recording the start of build {}: {e}", s.id);
                            continue;
                        }
                    }
                }
                if let Some(b) = &bus
                    && let Err(e) = store::run_put_foreground_progress(b, &s).await
                    && !warned
                {
                    eprintln!("hgl-ai: keeping the run on the hub: {e}");
                    warned = true;
                }
            }
        })
    };
    let c2 = cancel.clone();
    let progress_state = signal_state.clone();
    let driven = tokio::task::spawn_blocking(move || {
        driver::drive(&exec, &ws, &recipe, &meta, &opts, &c2, &mut |s| {
            let interrupted = progress_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .progress(s);
            if interrupted {
                c2.cancel();
            }
            let _ = tx.send(s.clone());
        })
    })
    .await
    .context("the build stopped")?;
    let _ = fwd.await;
    let mut s = driven.summary;
    if in_turn {
        let state = signal_state.lock().unwrap_or_else(|e| e.into_inner());
        mark_turn_interruption(&mut s, &state);
    }
    store::write_final(&run_dir, &s)?;
    if let Some(b) = &bus {
        match store::run_put(b, &s).await {
            Ok(()) => {
                if let Some(run) = &foreground {
                    run.forget();
                }
            }
            Err(e) => eprintln!("hgl-ai: keeping the run on the hub: {e}"),
        }
        if let (Some(to), Some(c)) = (&a.notify, &cfg) {
            let from = hgl_ai_proto::build::builder_inbox(&c.host)
                .or_else(|_| Seat::new(c.host.clone()))?;
            if let Err(e) = store::send_receipt(b, &from, to, &s, a.issue).await {
                eprintln!("hgl-ai: {e}");
            }
        }
    }
    print_summary(ctx, &s);
    Ok(s.status.exit_code())
}

use hgl_ai_build::request::choose;

/// What a foreground build of a whole recipe in an implementor's turn prints when this
/// host has a registered builder (hgl-ai#1797).
const HOLDS_TURN: &str =
    "hgl-ai: this build holds the turn; `[builder] worktree = true` sends it to the builder";

/// A foreground build of a whole recipe (no `--steps`; not a detached child's `--id`) in
/// an implementor's turn: the build [`HOLDS_TURN`] is for.
fn holds_turn_applies(in_turn: bool, role: Option<&str>, a: &RunArgs) -> bool {
    in_turn && role == Some("implementor") && a.steps.is_none() && a.id.is_none() && !a.detach
}

/// [`HOLDS_TURN`] when this host's builder (labelled `host`, this platform) is registered.
fn holds_turn_line(
    builders: &[hgl_ai_proto::build::BuilderRecord],
    host: &str,
) -> Option<&'static str> {
    let platform = Platform::current()?;
    choose(builders, platform, Some(host), None).map(|_| HOLDS_TURN)
}
pub use hgl_ai_build::request::choose_serving;

async fn run_worktree(ctx: &Ctx, a: RunArgs) -> anyhow::Result<i32> {
    for (given, what) in [
        (a.recipe.is_some(), "--recipe"),
        (a.head.is_some(), "--head"),
        (a.base.is_some(), "--base"),
        (a.pr_base.is_some(), "--pr-base"),
        (a.log_dir.is_some(), "--log-dir"),
        (a.build_dir.is_some(), "--build-dir"),
        (a.timeout.is_some(), "--timeout"),
    ] {
        if given {
            bail!("{what} is not used by a host-builder worktree run");
        }
    }
    let (cfg, bus) = connect(ctx).await?;
    let platform = Platform::current().context("this host has no builder platform")?;
    let src = source_dir(a.dir.clone())?.canonicalize()?;
    let repo = repo_name(a.repo.clone(), &src)?;
    let Some(stored) = store::recipe_get(&bus, &repo, a.recipe_rev).await? else {
        return Err(NotReady(store::missing_recipe(&repo, a.recipe_rev)).into());
    };
    if a.recipe.is_none() && a.recipe_rev.is_none() {
        warn_if_recipe_drifted(&cfg, &repo, stored.revision, stored.text.as_bytes()).await;
    }
    let seat = sender(&cfg)?;
    let task = task_dir().context("a worktree build needs HGL_AI_TASK_DIR")?;
    let task = hgl_ai_tree::read_task(&task)?;
    if task.repo != repo {
        bail!("the task is for {}, not {repo}", task.repo);
    }
    if a.issue != 0 && a.issue != task.issue {
        bail!(
            "--issue {} differs from the task's #{}",
            a.issue,
            task.issue
        );
    }
    // A private index stages the enclosing repository even from a subdirectory.
    if let Some(why) = worktree_repo_mismatch(&repo, &stored.recipe.repo, &src, &|dir, args| {
        git_raw_out(dir, args)
    }) {
        return Err(NotReady(why).into());
    }
    let issue = task.issue;
    let builders = bus.builders().await?;
    let steps = revision_steps(
        a.steps.clone(),
        a.recipe_rev,
        &stored.recipe,
        Some(platform),
    )?;
    // Only a local detached child inherits --id. A previous record for the
    // same snapshot could otherwise acknowledge a different step plan.
    let id = new_build_id();
    // Staged once a builder is chosen; `head` and `source` are the snapshot's.
    let worktree_trigger = if a.steps.is_some() {
        Some(Trigger::Manual)
    } else {
        a.recipe_rev.map(|_| Trigger::Full)
    };
    let mut job = BuildJob {
        v: if a.steps.is_some() {
            hgl_ai_proto::build::EXPLICIT_BUILD_VERSION
        } else if worktree_trigger.is_some() {
            TRIGGER_BUILD_VERSION
        } else {
            WORKTREE_BUILD_VERSION
        },
        measurement: false,
        worktree_trigger,
        at_ready: false,
        train_base: Vec::new(),
        id: id.clone(),
        repo: repo.clone(),
        head: String::new(),
        base: None,
        issue,
        steps,
        recipe_rev: Some(stored.revision),
        keep_going: a.keep_going,
        cold: false,
        worktree: true,
        source: None,
        verdict: None,
        full: false,
        reply_to: reply_seat(&id)?,
        notify: Some(seat.clone()),
        requester: seat.to_string(),
    };
    let needs = hgl_ai_build::request::sdk_needs(&stored.recipe, platform, &job);
    let Some(b) =
        choose_serving(&builders, platform, Some(&cfg.host), None, &needs).map_err(NotReady)?
    else {
        return Err(NotReady(format!(
            "no {platform} builder {} is registered on the hub",
            cfg.host
        ))
        .into());
    };
    if !b.reachable {
        eprintln!(
            "hgl-ai: builder {} is unreachable ({}); the job waits for it",
            b.label,
            b.reason.as_deref().unwrap_or("no reason given")
        );
    }
    let snapshot = hgl_ai_build::worktree::stage(&src, &cfg.snapshot_dir()?, &id)
        .map_err(anyhow::Error::msg)?;
    job.head = snapshot.head.clone();
    job.source = Some(snapshot.source.display().to_string());
    let discard = hgl_ai_build::worktree::ConsumedSnapshot::of(snapshot.source.parent(), &job);
    let note = hgl_ai_build::request::note(seat, &b, &job)?;
    job.check(&note).map_err(anyhow::Error::msg)?;
    // Cancellation during publish is ambiguous too. From here only a
    // confirmed rejection can retire the input before the builder does.
    discard.retain();
    let sent = match bus.send_tracked(&note).await {
        Ok(sent) => sent,
        Err(hgl_ai_bus::NoteSendError::Rejected(e)) => {
            drop(hgl_ai_build::worktree::ConsumedSnapshot::of(
                snapshot.source.parent(),
                &job,
            ));
            return Err(e.into());
        }
        Err(hgl_ai_bus::NoteSendError::Unconfirmed(e)) => {
            bail!(
                "build {id} may have been submitted to {}: {e}. Check `hgl-ai build status {id}`",
                b.label
            );
        }
    };
    await_record(&bus, &job, &b, sent).await?;
    super::audit::pending("build");
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "id": id,
                "builder": b.label,
                "head": snapshot.head,
                "source_head": snapshot.source_head,
                "tree": snapshot.tree,
                "worktree": true,
            })
        );
    } else {
        println!("{id}");
        eprintln!(
            "worktree sent to {}; its receipt will resume this task's session",
            b.label
        );
    }
    Ok(EXIT_OK)
}

/// A worktree build stages the enclosing checkout even from a subdirectory: compare the
/// resolved checkout repository with the requested one and its recipe.
fn worktree_repo_mismatch(
    repo: &str,
    recipe_repo: &str,
    src: &Path,
    git: &impl Fn(&str, &[&str]) -> Option<String>,
) -> Option<String> {
    let checkout = resolved_repo_with(src, git)?;
    driver::repository_mismatch(repo, recipe_repo, &checkout)
}

fn route_pushed_build(a: &mut RunArgs, turn: bool) -> anyhow::Result<()> {
    if a.platform.is_none()
        && turn
        && let Some(head) = pushed_task_head(a)
    {
        a.platform = Some(Target::Auto);
        a.head = Some(head);
    }
    if a.measurement && a.platform.is_none() {
        anyhow::bail!("--measurement requires a pushed build (use --platform auto)");
    }
    Ok(())
}

/// Only clean, published task commits travel. Leave local options, unknown
/// origins and work in progress on the existing foreground/snapshot paths.
fn pushed_task_head(a: &RunArgs) -> Option<String> {
    if a.dir.is_some()
        || a.recipe.is_some()
        || a.recipe_rev.is_some()
        || a.log_dir.is_some()
        || a.build_dir.is_some()
        || a.id.is_some()
        || a.pr_base.is_some()
        || a.timeout.is_some()
        || a.notify.is_some()
        || a.head.is_some()
        || a.detach
    {
        return None;
    }
    let root = task_dir()?;
    let task = hgl_ai_tree::read_task(&root).ok()?;
    let src = root.join("src");
    let origin = git_out(&src, &["remote", "get-url", "origin"])?;
    if driver::repo_from_url(&origin)? != task.repo {
        return None;
    }
    // A local-path origin is the requester's checkout; the selected builder fetches its
    // own configured source, which is not known to contain HEAD.
    if driver::is_local_origin(&origin) {
        return None;
    }
    if a.repo.as_ref().is_some_and(|r| r != &task.repo)
        || a.issue != 0 && a.issue != task.issue
        || !git_out(
            &src,
            &[
                "status",
                "--porcelain",
                "--ignore-submodules=none",
                "--untracked-files=normal",
            ],
        )?
        .is_empty()
    {
        return None;
    }
    let head = git_out(&src, &["rev-parse", "HEAD"])?;
    let refs = git_out(
        &src,
        &[
            "for-each-ref",
            "--points-at",
            &head,
            "--format=%(refname)",
            "refs/remotes/origin/",
        ],
    )?;
    (!refs.is_empty()).then_some(head)
}

/// The default branch of `repo` and its head on the checkout's `origin`, read when the
/// request is admitted (hgl-ai#2497). None when `origin` is another repository or the
/// remote cannot be read.
fn default_head(src: &Path, repo: &str) -> Option<request::DefaultBase> {
    let origin = git_out(src, &["remote", "get-url", "origin"])?;
    if !same_repo(&driver::repo_from_url(&origin)?, repo) {
        return None;
    }
    request::parse_default_head(&git_out(src, &["ls-remote", "--symref", "origin", "HEAD"])?)
}

/// Repository names compare by their one key ([`hgl_ai_proto::repo_key`]).
fn same_repo(a: &str, b: &str) -> bool {
    hgl_ai_proto::repo_key(a) == hgl_ai_proto::repo_key(b)
}

/// The base a pushed request takes at admission (hgl-ai#2497), and the refusal of a seat's
/// pull-request build that still has none (hgl-ai#2471). `--base none` and a
/// `--recipe-rev` run with no `--steps` (it names every step of the revision once the
/// platform is chosen) keep no base; otherwise [`request::admit_base`] decides, with the
/// checkout's branch and the default head read only when the job wants a base. `seat`:
/// the sender when it is a seat other than the controller; a revision run is not refused,
/// as the builder sees its named steps. Err (exit 3): a pull request still base-less.
fn admit_request_base(
    job: &mut BuildJob,
    base: Option<&str>,
    recipe_rev: Option<u64>,
    seat: Option<&Seat>,
    branch: impl FnOnce() -> Option<String>,
    default: impl FnOnce() -> Option<request::DefaultBase>,
) -> anyhow::Result<Option<request::DefaultBase>> {
    let revision_run = recipe_rev.is_some() && job.steps.is_none();
    let chosen =
        if base == Some(request::NO_BASE) || revision_run || !request::wants_base(job, true) {
            None
        } else {
            let default = default();
            let off = match (branch(), &default) {
                (Some(b), Some(d)) => b != d.branch,
                _ => true,
            };
            request::admit_base(job, off, default, seat.is_some()).map_err(NotReady)?
        };
    if let Some(seat) = seat
        && !revision_run
        && let Some(why) = job.refused_without_base(seat, true)
    {
        return Err(NotReady(why).into());
    }
    Ok(chosen)
}

// Apply before explicit selection and the SDK fallback too. Older builders
// terminate an unknown envelope without recording a run or sending a receipt.
fn require_measurement_support(
    builders: &mut Vec<hgl_ai_proto::build::BuilderRecord>,
) -> anyhow::Result<()> {
    builders.retain(|b| b.measurement_jobs);
    if builders.is_empty() {
        return Err(NotReady(
            "no matching builder advertises support for --measurement (job version 6)".into(),
        )
        .into());
    }
    Ok(())
}

async fn run_remote(ctx: &Ctx, a: RunArgs) -> anyhow::Result<i32> {
    let platform = match a.platform.expect("checked") {
        Target::Platform(p) => Some(p),
        Target::Auto => None,
    };
    let turn = in_turn();
    let (cfg, bus) = connect(ctx).await?;
    let src = source_dir(a.dir.clone())?;
    let repo = repo_name(a.repo.clone(), &src)?;
    let head = match &a.head {
        Some(h) => h.clone(),
        None => git_out(&src, &["rev-parse", "HEAD"])
            .ok_or_else(|| anyhow::anyhow!("no commit in {}; give --head SHA", src.display()))?,
    };
    hgl_ai_proto::check_head(&head)?;
    if a.head.is_none() && git_out(&src, &["status", "--porcelain"]).is_some_and(|s| !s.is_empty())
    {
        eprintln!(
            "hgl-ai: uncommitted changes are not part of a build on another host; building {}",
            &head[..12]
        );
    }
    let Some(stored) = store::recipe_get(&bus, &repo, a.recipe_rev).await? else {
        return Err(NotReady(store::missing_recipe(&repo, a.recipe_rev)).into());
    };
    if a.recipe.is_none() && a.recipe_rev.is_none() {
        warn_if_recipe_drifted(&cfg, &repo, stored.revision, stored.text.as_bytes()).await;
    }
    // The task's pull request, so a `--notify` receipt resumes the seat's task.
    let issue = match (
        a.issue,
        task_dir().and_then(|t| hgl_ai_tree::read_task(&t).ok()),
    ) {
        (0, Some(t)) if t.repo == repo => t.issue,
        (n, _) => n,
    };
    // The builder that holds the change's slot builds it warm (hgl-ai#1065). A cold
    // request does not prefer that holder: whichever builder takes it starts afresh.
    let slot = hgl_ai_proto::build::ChangeSlot::of(&repo, issue, &head);
    let change = (!a.cold).then_some(&slot);
    let mut builders = request::live_builders(&bus).await?;
    builders.retain(|b| {
        platform.is_none_or(|p| p == b.platform) && a.builder.as_ref().is_none_or(|l| l == &b.label)
    });
    if a.measurement {
        require_measurement_support(&mut builders)?;
    }
    if a.builder.is_none() {
        builders = request::committed(&bus, builders).await?;
    }
    let steps = a.steps.clone();
    let id = new_build_id();
    let reply = reply_seat(&id)?;
    let mut job = BuildJob {
        measurement: a.measurement,
        worktree_trigger: a.steps.is_some().then_some(Trigger::Manual),
        at_ready: false,
        train_base: Vec::new(),
        v: if a.measurement {
            hgl_ai_proto::build::MEASUREMENT_BUILD_VERSION
        } else if a.steps.is_some() {
            hgl_ai_proto::build::EXPLICIT_BUILD_VERSION
        } else if a.cold {
            COLD_BUILD_VERSION
        } else {
            BUILD_VERSION
        },
        id: id.clone(),
        repo: repo.clone(),
        head: head.clone(),
        base: a.base.clone().filter(|b| b != request::NO_BASE),
        issue,
        steps,
        recipe_rev: Some(stored.revision),
        keep_going: a.keep_going,
        cold: a.cold,
        worktree: false,
        source: None,
        verdict: None,
        full: false,
        reply_to: reply.clone(),
        notify: if turn {
            Some(sender(&cfg)?)
        } else {
            a.notify.clone()
        },
        requester: requester(Some(&cfg)),
    };
    // With no base nothing is compared and every step runs (hgl-ai#2497): a pull request,
    // or a branch other than the default, merges onto the default branch's head.
    // A seat's build the builder would refuse (hgl-ai#2471) is refused before one is chosen.
    let is_seat =
        std::env::var("HGL_AI_SEAT").is_ok_and(|me| !me.is_empty() && me != cfg.github.controller);
    let me = sender(&cfg)?;
    if let Some(d) = admit_request_base(
        &mut job,
        a.base.as_deref(),
        a.recipe_rev,
        is_seat.then_some(&me),
        || git_out(&src, &["symbolic-ref", "--quiet", "--short", "HEAD"]),
        || default_head(&src, &repo),
    )? {
        eprintln!("hgl-ai: {}", d.line());
    }
    // An ordinary request carries no caller-supplied train parts. The builder
    // recovers them from the gate completion and verifies the projected SHA.
    let mut projected = HashSet::new();
    for p in builders.iter().map(|b| b.platform).collect::<HashSet<_>>() {
        if store::rerun::needs_projection(&bus, &job, p).await? {
            projected.insert(p);
        }
    }
    let supports_base = |b: &hgl_ai_proto::build::BuilderRecord| {
        !projected.contains(&b.platform) || b.projected_bases
    };
    builders.retain(supports_base);
    let b = if let Some(label) = a.builder.as_deref() {
        let p = platform
            .or_else(|| builders.first().map(|b| b.platform))
            .ok_or_else(|| NotReady(format!("no builder {label} is registered")))?;
        let needs = request::sdk_needs(&stored.recipe, p, &job);
        choose_serving(&builders, p, Some(label), change, &needs)
            .map_err(NotReady)?
            .ok_or_else(|| NotReady(format!("no {p} builder {label} is registered")))?
    } else if let Some(b) = request::least_loaded(&builders, &stored.recipe, &job, change) {
        b.clone()
    } else if let Some(p) = platform {
        // Preserve the explicit-platform fallback for an older builder that
        // does not advertise SDKs, and its missing-SDK retry.
        let needs = request::sdk_needs(&stored.recipe, p, &job);
        choose_serving(&builders, p, None, change, &needs)
            .map_err(NotReady)?
            .ok_or_else(|| NotReady(format!("no {p} builder is registered on the hub")))?
    } else {
        return Err(NotReady(format!(
            "no reachable builder supports the requested steps and SDKs of {repo}"
        ))
        .into());
    };
    let platform = b.platform;
    job.steps = revision_steps(job.steps, a.recipe_rev, &stored.recipe, Some(platform))?;
    let needs = request::sdk_needs(&stored.recipe, platform, &job);
    if !b.reachable {
        eprintln!(
            "hgl-ai: builder {} is unreachable ({}); the job waits for it",
            b.label,
            b.reason.as_deref().unwrap_or("no reason given")
        );
    }
    eprintln!(
        "hgl-ai: builder {}: {}",
        b.label,
        hgl_ai_build::request::why(&builders, &b, a.builder.as_deref(), change)
    );
    let note = hgl_ai_build::request::note(sender(&cfg)?, &b, &job)?;
    job.check(&note).map_err(anyhow::Error::msg)?;
    let sent = if a.builder.is_none() {
        bus.send_with_id(&note, &format!("auto-build-{id}")).await?
    } else {
        bus.send(&note).await?
    };
    if a.detach || turn {
        await_record(&bus, &job, &b, sent).await?;
        super::audit::pending("build");
        if ctx.json {
            println!("{}", serde_json::json!({ "id": id, "builder": b.label }));
        } else {
            println!("{id}");
            if turn {
                eprintln!(
                    "sent to {}; its receipt will resume this task's session",
                    b.label
                );
            } else {
                eprintln!(
                    "sent to {}; `hgl-ai build wait {id}` prints the summary",
                    b.label
                );
            }
        }
        return Ok(EXIT_OK);
    }
    let deadline = a.timeout.map(|t| Instant::now() + t);
    let mut b = b;
    let mut retried = false;
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let Some(s) = wait_remote(&bus, &job.id, Some(&b.label), left).await? else {
            eprintln!(
                "hgl-ai: build {} has not ended; `hgl-ai build wait {}`",
                job.id, job.id
            );
            return Ok(EXIT_FAIL);
        };
        // A builder whose record predates its SDK keys did not run it: once, on one that
        // advertises them (hgl-ai#1690).
        let next = if retried || a.builder.is_some() {
            None
        } else {
            let mut candidates = bus.builders().await?;
            candidates.retain(|b| supports_base(b) && (!job.measurement || b.measurement_jobs));
            hgl_ai_build::request::reroute(
                &candidates,
                &stored.recipe,
                &s,
                platform,
                change,
                &needs,
            )
        };
        let Some(next) = next else {
            print_summary(ctx, &s);
            return Ok(s.status.exit_code());
        };
        retried = true;
        let missing = hgl_ai_build::request::summary_missing_sdks(&s);
        job.id = new_build_id();
        job.reply_to = reply_seat(&job.id)?;
        eprintln!(
            "hgl-ai: build {} on {} lacked sdk:{}; retrying once as {} on {}",
            s.id,
            s.host,
            missing.into_iter().collect::<Vec<_>>().join(", sdk:"),
            job.id,
            next.label
        );
        let note = request::note(sender(&cfg)?, &next, &job)?;
        // The queue re-offer path only knows recipe keys, so pin a tag retry
        // to the peer selected from its advertised tags and provisioning access.
        let prefix = if s
            .reason
            .as_deref()
            .and_then(request::missing_hgraph_tag)
            .is_some()
        {
            "sdk-retry"
        } else {
            "auto-build"
        };
        bus.send_with_id(&note, &format!("{prefix}-{}", job.id))
            .await?;
        b = next;
    }
}

/// How long a job sent and not waited for may go without a hub record (hgl-ai#1530). A
/// builder records each job it accepts, queued or started, within seconds.
const RECORD_WAIT: Duration = Duration::from_secs(60);
/// How often [`await_record`] looks.
const RECORD_POLL: Duration = Duration::from_millis(500);

/// Selection can predate a long snapshot stage. Only a fresh listing after
/// publish can confirm the selected inbox still accepts work during drain.
fn still_draining(
    selected: &hgl_ai_proto::build::BuilderRecord,
    current: &[hgl_ai_proto::build::BuilderRecord],
) -> bool {
    choose(current, selected.platform, Some(&selected.label), None)
        .is_some_and(|b| b.inbox == selected.inbox && b.state == "draining")
}

/// An active lane must record the job. During drain its bounded queue can
/// stay full until resume. A fresh JetStream publish ACK proves this exact
/// request is durable even before the lane can assign a queue position.
async fn await_record(
    bus: &Bus,
    job: &BuildJob,
    builder: &hgl_ai_proto::build::BuilderRecord,
    sent: hgl_ai_bus::SendReceipt,
) -> anyhow::Result<()> {
    let fresh = sent.seq > 0 && !sent.duplicate;
    let poll = Duration::from_secs(5);
    let mut recheck = tokio::time::Instant::now();
    if builder.state != "draining" {
        recheck += poll;
    }
    recorded_within(&job.id, &builder.label, || {
        let check_drain = fresh && tokio::time::Instant::now() >= recheck;
        if check_drain {
            recheck = tokio::time::Instant::now() + poll;
        }
        async move {
            if let Some(s) = store::run_get(bus, &job.id).await? {
                anyhow::ensure!(
                    s.builder_job
                        && s.id == job.id
                        && s.repo == job.repo
                        && s.head.as_ref() == Some(&job.head)
                        && s.base == job.base
                        && s.worktree == job.worktree
                        && s.requester.as_ref() == Some(&job.requester),
                    "the recorded build belongs to another request"
                );
                if s.status != BuildStatus::Queued || s.queue_position.is_some() {
                    return Ok(true);
                }
            }
            let draining = check_drain && Box::pin(bus.builders()).await
                .is_ok_and(|lanes| still_draining(builder, &lanes));
            if draining {
                eprintln!(
                    "hgl-ai: build {} queued in {}'s inbox during drain. Its position will appear when the builder takes it.",
                    job.id, builder.label
                );
            }
            Ok(draining)
        }
    })
    .await
}

/// [`await_record`] with the hub lookup given, on the runtime's clock.
async fn recorded_within<F: std::future::Future<Output = anyhow::Result<bool>>>(
    id: &str,
    builder: &str,
    mut recorded: impl FnMut() -> F,
) -> anyhow::Result<()> {
    // Every lookup ends by the deadline too, and a failed one says what was sent: the job
    // is published either way and may still start (hgl-ai#1530).
    let sent = |why: String| {
        anyhow::anyhow!(
            "build {id} was sent to {builder}, but {why}. It stays in {builder}'s inbox and may still start; check `hgl-ai builder list` and `hgl-ai build status {id}` before sending it again"
        )
    };
    // The deadline is checked before each lookup and before an answer counts: a lookup
    // that answers at the deadline, or a poll that wakes at it, does not (r23).
    let deadline = tokio::time::Instant::now() + RECORD_WAIT;
    let open = || tokio::time::Instant::now() < deadline;
    while open() {
        match tokio::time::timeout_at(deadline, recorded()).await {
            Ok(Ok(true)) if open() => return Ok(()),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(sent(format!("looking up its record failed: {e:#}"))),
            Err(_) => break,
        }
        if open() {
            tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + RECORD_POLL)).await;
        }
    }
    Err(sent(format!(
        "no builder recorded it within {}s: it is neither queued nor running on the hub",
        RECORD_WAIT.as_secs()
    )))
}

async fn with_progress<T>(
    receipt: impl Future<Output = T>,
    progress: impl Future<Output = ()>,
    budget: Duration,
) -> T {
    tokio::pin!(receipt);
    tokio::select! {
        biased;
        answer = &mut receipt => answer,
        _ = tokio::time::timeout(budget, progress) => receipt.await,
    }
}

/// Wait for the receipt of `id`, or the hub's final summary of it. With `builder`, give up
/// when its record is gone for three checks in a row (the job stays in its inbox).
async fn wait_remote(
    bus: &Bus,
    id: &str,
    builder: Option<&str>,
    timeout: Option<Duration>,
) -> anyhow::Result<Option<Summary>> {
    let reply = reply_seat(id)?;
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut gone = 0;
    let mut last_generation = 0;
    let mut seen = 0;
    let mut shown = None;
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if left.is_some_and(|l| l.is_zero()) {
            return Ok(None);
        }
        let step = left.unwrap_or(Duration::MAX).min(Duration::from_secs(30));
        // Only the builder's receipt of this build counts; another note on the address
        // (a stray or a forged one) is passed over once, the hub's copy standing in.
        // Progress is advisory. An unavailable KV lookup cannot delay the
        // receipt, consume extra wait time, or fail the wait.
        let progress = async {
            if let Ok(Some(s)) = store::run_get(bus, id).await
                && !s.status.is_final()
            {
                let state = (s.host, s.status, s.queue_position, s.reason);
                if shown.as_ref() != Some(&state) {
                    let place = state
                        .2
                        .map(|n| format!(", position {n}"))
                        .unwrap_or_default();
                    let why = state
                        .3
                        .as_deref()
                        .map(|s| format!(" ({})", hgl_ai_proto::redact::single_line(s, 240)))
                        .unwrap_or_default();
                    eprintln!("build {id} on {}: {}{place}{why}", state.0, state.1);
                    shown = Some(state);
                }
            }
        };
        let received =
            with_progress(bus.next_build_reply(&reply, seen, step), progress, step).await?;
        let quiet_poll = received.is_none();
        let moved = hgl_ai_build::request::movement(bus, id).await?;
        if let Some((reply, msg_id)) = received {
            seen = reply.seq;
            match store::resolve_receipt(bus, &reply, msg_id.as_deref(), Some(id)).await? {
                store::ReceiptCheck::Valid(resolved) => {
                    return Ok(Some(resolved.summary));
                }
                store::ReceiptCheck::Invalid(why) => {
                    tracing::warn!("build {id}: {why}; reading the hub's copy");
                }
            }
        }
        // An orphan stop is terminal, even if the delivery never gets a receipt.
        if let Some(s) = store::run_get(bus, id).await?
            && (matches!(
                s.status,
                BuildStatus::Pass | BuildStatus::Fail | BuildStatus::NotRun
            ) || hgl_ai_build::orphan::is_orphan_stop(&s)
                || s.status == BuildStatus::Stopped
                    && s.reason.as_deref().is_some_and(store::requested_stop))
        {
            return Ok(Some(s));
        }
        if quiet_poll && let Some(original) = builder {
            let (generation, label) = match &moved {
                None => (0, original),
                Some(m) => {
                    // Terminal expiry has no builder to monitor. Its retained receipt
                    // may still be the only result after the run summary is trimmed.
                    let Some(label) = m.to.as_deref() else {
                        continue;
                    };
                    (m.through, label)
                }
            };
            if generation != last_generation {
                gone = 0;
                last_generation = generation;
            }
            let live = bus.builders().await?.iter().any(|b| b.label == label);
            gone = if live { 0 } else { gone + 1 };
            if gone >= 3 {
                bail!(
                    "builder {label} went away; the job waits in its inbox (`hgl-ai build status {id}`)"
                );
            }
        }
    }
}

async fn compare(ctx: &Ctx, a: CompareArgs) -> anyhow::Result<i32> {
    if a.pr == 0 {
        return Err(NotReady("a verdict comparison needs a pull request".into()).into());
    }
    hgl_ai_proto::check_head(&a.head)?;
    hgl_ai_proto::check_head(&a.base)?;
    let Some(platform) = hgl_ai_proto::build::verdict_platform(&a.name) else {
        return Err(NotReady(format!(
            "verdict {}: not a platform's name (linux, macos or mac, windows)",
            a.name
        ))
        .into());
    };
    let (cfg, bus) = connect(ctx).await?;
    let Some(stored) = store::recipe_get(&bus, &a.repo, None).await? else {
        return Err(NotReady(store::missing_recipe(&a.repo, None)).into());
    };
    let builders = bus.builders().await?;
    let sender = sender(&cfg)?;
    let requester = requester(Some(&cfg));
    let slot = hgl_ai_proto::build::ChangeSlot::of(&a.repo, a.pr, &a.head);
    let deadline = Instant::now() + a.timeout;
    let now = hgl_ai_proto::utc_now_stamp();
    let mut pending = Vec::new();
    for cold in [false, true] {
        let key = if cold {
            hgl_ai_proto::build::cold_verdict_key(
                &a.repo,
                a.pr,
                &a.name,
                &a.head,
                &a.base,
                stored.revision,
            )
        } else {
            hgl_ai_proto::build::verdict_key(
                &a.repo,
                a.pr,
                &a.name,
                &a.head,
                &a.base,
                stored.revision,
            )
        };
        let current = store::recorded_verdict(&bus, &key, &a.head, &a.base).await?;
        if current.as_ref().is_some_and(VerdictValue::judged) {
            continue;
        }
        let follow = current.as_ref().filter(|v| !v.expired(&now)).and_then(|v| {
            (v.word == VerdictWord::Running)
                .then(|| v.id.as_deref().zip(v.builder.as_deref()))
                .flatten()
                .filter(|(id, _)| check_build_id(id).is_ok())
                .map(|(id, builder)| (id.to_string(), builder.to_string()))
        });
        let (id, builder) = match follow {
            Some(follow) => follow,
            None => {
                let id = new_build_id();
                let job = BuildJob {
                    measurement: false,
                    worktree_trigger: None,
                    at_ready: false,
                    train_base: Vec::new(),
                    v: if cold {
                        COLD_BUILD_VERSION
                    } else {
                        BUILD_VERSION
                    },
                    id: id.clone(),
                    repo: a.repo.clone(),
                    head: a.head.clone(),
                    base: Some(a.base.clone()),
                    issue: a.pr,
                    steps: None,
                    recipe_rev: None,
                    keep_going: false,
                    cold,
                    worktree: false,
                    source: None,
                    verdict: Some(a.name.clone()),
                    full: false,
                    reply_to: reply_seat(&id)?,
                    notify: None,
                    requester: requester.clone(),
                };
                let needs = hgl_ai_build::request::sdk_needs(&stored.recipe, platform, &job);
                let Some(b) = choose_serving(
                    &builders,
                    platform,
                    a.builder.as_deref(),
                    (!cold).then_some(&slot),
                    &needs,
                )
                .map_err(NotReady)?
                else {
                    return Err(NotReady(match &a.builder {
                        Some(l) => format!("no {platform} builder {l} is registered"),
                        None => format!("no {platform} builder is registered on the hub"),
                    })
                    .into());
                };
                eprintln!(
                    "hgl-ai: builder {}: {}",
                    b.label,
                    hgl_ai_build::request::why(
                        &builders,
                        &b,
                        a.builder.as_deref(),
                        (!cold).then_some(&slot),
                    )
                );
                if a.builder.is_some() {
                    request::send_recorded(&bus, sender.clone(), &b, &job).await?;
                } else {
                    let mut queued = request::queued(&job, &b);
                    queued.recipe_rev = Some(stored.revision);
                    store::run_put(&bus, &queued).await?;
                    let note = request::note(sender.clone(), &b, &job)?;
                    bus.send_with_id(&note, &format!("auto-build-{id}")).await?;
                }
                (id, b.label)
            }
        };
        pending.push((id, builder));
    }
    for (id, builder) in pending {
        let left = deadline.saturating_duration_since(Instant::now());
        if wait_remote(&bus, &id, Some(&builder), Some(left))
            .await?
            .is_none()
        {
            return Err(NotReady(format!(
                "build {id} has not ended; `hgl-ai build wait {id}`"
            ))
            .into());
        }
    }
    let mut verdicts = Vec::new();
    for cold in [false, true] {
        let key = if cold {
            hgl_ai_proto::build::cold_verdict_key(
                &a.repo,
                a.pr,
                &a.name,
                &a.head,
                &a.base,
                stored.revision,
            )
        } else {
            hgl_ai_proto::build::verdict_key(
                &a.repo,
                a.pr,
                &a.name,
                &a.head,
                &a.base,
                stored.revision,
            )
        };
        let Some(v) = store::recorded_verdict(&bus, &key, &a.head, &a.base)
            .await?
            .filter(VerdictValue::judged)
        else {
            return Err(NotReady(format!(
                "{} verdict is not judged; comparison did not run",
                if cold { "cold" } else { "warm" }
            ))
            .into());
        };
        verdicts.push(v);
    }
    let [warm, cold] = verdicts.try_into().expect("two verdicts");
    let different = warm.word != cold.word;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "repo": a.repo,
                "pr": a.pr,
                "name": a.name,
                "head": a.head,
                "main": a.base,
                "recipe": stored.revision,
                "warm": warm.render(),
                "cold": cold.render(),
                "different": different,
            })
        );
    } else {
        println!(
            "{} #{} {}: {}",
            a.repo,
            a.pr,
            a.name,
            if different { "DIFFERENT" } else { "MATCH" }
        );
        println!("  warm: {}", warm.render());
        println!("  cold: {}", cold.render());
    }
    Ok(if different { EXIT_FAIL } else { EXIT_OK })
}

async fn gate(
    ctx: &Ctx,
    repo: &str,
    pr: Option<u64>,
    ahead: &[ahead::Target],
    wait: bool,
    timeout: Duration,
) -> anyhow::Result<i32> {
    use hgl_ai_gh::gate::VerdictState;
    let (cfg, bus) = connect(ctx).await?;
    let s = hgl_ai_gh::Settings::from_config(&cfg)?;
    // A seat holds no forge credential (hgl-ai#2471): it asks the coordinator, which reads
    // the forge and starts the gate. Anyone else reads the forge here.
    let asking = gate_asks(&s);
    let direct = if let Some(seat) = &asking {
        if pr.is_none() {
            return Err(NotReady(format!(
                "{seat} is a seat: it asks the gate of one pull request; --ahead is the controller's"
            ))
            .into());
        }
        None
    } else {
        Some((
            super::gh::repo_gh_checked(&cfg, &s, repo, GhLaunch::Operator).await?,
            super::gh::gate_builds(&cfg)?,
        ))
    };
    // A lost build (its builder gone, past its bound) is asked again on a live builder by
    // each round, as `gh land` does.
    let deadline = Instant::now() + timeout;
    let mut shown = String::new();
    let mut refreshing_since: Option<Instant> = None;
    let mut queue = ahead::Queue::default();
    let subject = pr.map_or_else(|| format!("{repo} --ahead"), |n| format!("{repo} #{n}"));
    loop {
        let round = match (&asking, &direct, pr) {
            (Some(seat), _, Some(pr)) => hgl_ai_gh::builds::seat::ask(
                &bus,
                seat,
                repo,
                pr,
                // One deadline: the coordinator's watchdog, or what is left of --timeout.
                tokio::time::Instant::now()
                    + hgl_ai_gh::builds::seat::WATCHDOG
                        .min(deadline.saturating_duration_since(Instant::now())),
            )
            .await
            .map_err(super::gh::lift)?,
            (_, Some((gh, builds)), _) => {
                gate_round(gh, &s, &bus, builds, repo, pr, ahead, &mut queue)
                    .await
                    .map_err(super::gh::lift)?
            }
            _ => unreachable!("a seat asks for one pull request"),
        };
        let mut lines = round.lines;
        let mut states = Vec::new();
        let stopped = round.stopped;
        let awaiting_refill = round.awaiting_refill;
        let order = round.order;
        for hgl_ai_gh::builds::seat::Row { title, states: row } in round.rows {
            lines.push_str(&title);
            lines.push('\n');
            if row.is_empty() {
                lines.push_str("local-verdicts-skipped:paths-only\n");
            }
            for (n, st) in &row {
                let l = match st {
                    VerdictState::Pass(v) => format!("{n} pass: {v}"),
                    VerdictState::Fail(v) => format!("{n} FAIL: {v}"),
                    VerdictState::NotRun(w) => format!("{n} NOT RUN: {w}"),
                    VerdictState::Building(w) => format!("{n} building: {w}"),
                    VerdictState::Missing(w) => {
                        format!("{n} missing: {}", w.as_deref().unwrap_or("none"))
                    }
                };
                lines.push_str(&l);
                lines.push('\n');
            }
            states.extend(row);
        }
        if let Some(reason) = &stopped {
            if !awaiting_refill {
                lines.push_str("blocked: ");
            }
            lines.push_str(reason);
            lines.push('\n');
        } else if awaiting_refill {
            lines.push_str("waiting for the coordinator to refill missing builds\n");
        }
        if lines != shown {
            print!("{lines}");
            shown = lines;
        }
        // A stale landing order is the coordinator's to rebuild. Give it a
        // bounded time, then say what the gate waits on (hgl-ai#2463).
        let refreshing = stopped.is_some() && awaiting_refill;
        let now = Instant::now();
        let since = if refreshing {
            *refreshing_since.get_or_insert(now)
        } else {
            refreshing_since = None;
            now
        };
        let waited = now.duration_since(since);
        if wait && refreshing && refresh_expired(waited, deadline.saturating_duration_since(now)) {
            return Err(NotReady(refresh_timeout(
                &subject,
                &order,
                waited,
                stopped.as_deref().unwrap_or_default(),
            ))
            .into());
        }
        if let Some(code) = gate_result(
            &states,
            stopped.is_some(),
            awaiting_refill,
            wait && Instant::now() < deadline,
        ) {
            if code == super::EXIT_NOT_READY && stopped.is_none() {
                return Err(
                    NotReady(format!("{subject}: local build verdicts not all judged")).into(),
                );
            }
            return Ok(code);
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

/// One look at the gate of `repo#pr` (or of the `ahead` targets), as `hgl-ai build gate`
/// reads it. The same for a command with the forge's credential and for the coordinator
/// answering a seat (hgl-ai#2471); `queue` is the command's across its `--wait` rounds.
#[allow(clippy::too_many_arguments, clippy::result_large_err)]
pub(super) async fn gate_round(
    gh: &hgl_ai_gh::exec::GhCli,
    s: &hgl_ai_gh::Settings,
    bus: &Bus,
    builds: &hgl_ai_gh::gate::GateBuilds,
    repo: &str,
    pr: Option<u64>,
    targets: &[ahead::Target],
    queue: &mut ahead::Queue,
) -> hgl_ai_gh::Result<hgl_ai_gh::builds::seat::Round> {
    use hgl_ai_gh::builds::seat::{Round, Row};
    let subject = pr.map_or_else(|| format!("{repo} --ahead"), |n| format!("{repo} #{n}"));
    let mut round = Round::default();
    if let Some(pr) = pr.filter(|_| !s.gate_ahead(repo)) {
        let (head, main, states) =
            hgl_ai_gh::builds::gate(gh, s, bus, builds, repo, pr, None).await?;
        round.rows.push(Row {
            title: format!("{subject} head {} on main {}", &head[..12], &main[..12]),
            states,
        });
        return Ok(round);
    }
    let forge = hgl_ai_gh::forge::for_repo(gh, s, repo)?;
    let single = pr.map(ahead::Target::from);
    let targets = single.as_ref().map_or(targets, std::slice::from_ref);
    let report = Box::pin(queue.poll(&forge, s, bus, builds, repo, targets)).await?;
    round.stopped = report.stopped;
    round.awaiting_refill = report.awaiting_refill;
    round.order = report.order;
    for message in report.messages {
        round.lines.push_str(&message);
        round.lines.push('\n');
    }
    for id in report.still_running {
        round.lines.push_str(&format!(
            "{repo} superseded build {id} is running and will finish\n"
        ));
    }
    let base = if s.gate_ahead(repo) { "base" } else { "main" };
    round.rows = report
        .positions
        .into_iter()
        .map(|p| Row {
            title: format!(
                "{repo} #{} head {} on {base} {} tree {}",
                p.pr, p.head, p.base, p.tree
            ),
            states: p.states,
        })
        .collect();
    Ok(round)
}

/// The seat that asks the coordinator for its gate (hgl-ai#2471): `HGL_AI_SEAT` names it,
/// and it is not the controller's, which reads the forge itself. A command outside a seat
/// has the operator's own credential.
fn gate_asks(s: &hgl_ai_gh::Settings) -> Option<Seat> {
    asking_seat(std::env::var("HGL_AI_SEAT").ok().as_deref(), &s.controller)
}

fn asking_seat(me: Option<&str>, controller: &Seat) -> Option<Seat> {
    let seat = me.filter(|m| !m.is_empty())?.parse::<Seat>().ok()?;
    (&seat != controller).then_some(seat)
}

/// The longest the gate waits for the coordinator to refresh its projection.
const REFRESH_WAIT: Duration = Duration::from_secs(600);

/// `remaining` is what is left of the overall `--timeout`.
fn refresh_expired(waited: Duration, remaining: Duration) -> bool {
    remaining.is_zero() || waited >= REFRESH_WAIT
}

fn refresh_timeout(subject: &str, order: &[u64], waited: Duration, why: &str) -> String {
    let order = order
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{subject}: gave up after {}s waiting for the coordinator to project landing order [{order}] ({why}); \
         a merged or closed PR in the order, or a stopped coordinator, holds it",
        waited.as_secs()
    )
}

/// A blocked follower prevents success but does not shorten the wait for
/// builds already requested for the valid prefix.
fn gate_result(
    states: &[hgl_ai_gh::gate::VerdictResult],
    blocked: bool,
    awaiting_refill: bool,
    can_wait: bool,
) -> Option<i32> {
    use hgl_ai_gh::gate::VerdictState;
    if states
        .iter()
        .any(|(_, st)| matches!(st, VerdictState::Fail(_) | VerdictState::NotRun(_)))
    {
        Some(EXIT_FAIL)
    } else if can_wait
        && (awaiting_refill
            || states
                .iter()
                .any(|(_, st)| matches!(st, VerdictState::Building(_))))
    {
        None
    } else if blocked
        || !states
            .iter()
            .all(|(_, st)| matches!(st, VerdictState::Pass(_)))
    {
        Some(super::EXIT_NOT_READY)
    } else {
        Some(EXIT_OK)
    }
}

/// A local run's directory: --log-dir, the task's, or this host's.
fn find_local(id: &str, arg: Option<PathBuf>, cfg: Option<&Config>) -> Option<PathBuf> {
    let found = |d: &Path| d.join(store::STATUS_FILE).is_file() || d.join("pid").is_file();
    let mut dirs = Vec::new();
    if let Some(a) = arg {
        // A root of runs, or the run's own directory (a summary's `log_dir`).
        if a.file_name().is_some_and(|n| n == id) {
            dirs.push(a.clone());
        }
        dirs.push(a.join(id));
    }
    dirs.extend(task_dir().map(|t| t.join("build-logs").join(id)));
    dirs.push(data_dir(cfg).join("build-logs").join(id));
    // This host's builders keep theirs under `<work_root>/builder/logs/<label>/`.
    if let Some(root) = cfg.and_then(|c| c.work_root().ok())
        && let Ok(rd) = std::fs::read_dir(root.join("builder").join("logs"))
    {
        dirs.extend(rd.flatten().map(|e| e.path().join(id)));
    }
    dirs.into_iter().find(|d| found(d))
}

fn read_task_log(
    cfg: &Config,
    id: &str,
    step: Option<&str>,
    bytes: Option<&str>,
) -> Option<Result<Vec<u8>, String>> {
    let root = cfg.work_root().ok()?.canonicalize().ok()?;
    for seat in std::fs::read_dir(&root).ok()?.flatten() {
        let seat_name = seat.file_name();
        let Some(name) = seat_name.to_str() else {
            continue;
        };
        if [CLONES, SALVAGE, SNAPSHOTS].contains(&name)
            || name.parse::<Seat>().is_err()
            || !seat.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let Ok(tasks) = std::fs::read_dir(seat.path()) else {
            continue;
        };
        for task in tasks.flatten() {
            let task_name = task.file_name();
            if !task_name
                .to_str()
                .is_some_and(|n| n == INBOX || parse_task_dir_name(n).is_some())
            {
                continue;
            }
            let run = Path::new(&seat_name)
                .join(task_name)
                .join("build-logs")
                .join(id);
            if let Some(data) =
                hgl_ai_build::log::read_retained(&root, &run, id, &cfg.host, step, bytes)
            {
                return Some(data);
            }
        }
    }
    None
}

/// The local status, marked when its process is gone before the end: the running step
/// stops, and an earlier failed step keeps its `fail` verdict (hgl-ai#306).
/// A run of `build run` on this host keeps its process id in `pid`; a builder's runs do
/// not (the builder service runs them), and their end is read from the hub.
fn local_run(dir: &Path) -> bool {
    dir.join("pid").is_file()
}

fn local_process_gone(dir: &Path) -> bool {
    local_run(dir)
        && !pid_alive(
            std::fs::read_to_string(dir.join("pid"))
                .ok()
                .and_then(|p| p.trim().parse().ok())
                .unwrap_or(0),
        )
}

fn local_status(dir: &Path) -> Option<Summary> {
    let mut s = store::read_status(dir)?;
    if !local_run(dir) {
        return Some(s);
    }
    let pid: i32 = std::fs::read_to_string(dir.join("pid"))
        .ok()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(0);
    if !s.status.is_final() && !pid_alive(pid) {
        // The process ended the steps it could; an earlier failed step keeps its
        // `fail` verdict (hgl-ai#306): the death did not cause the failure.
        for step in &mut s.steps {
            if step.status == StepStatus::Running {
                step.status = StepStatus::Stopped;
            }
        }
        s.status = summary::overall(&s.steps);
        if s.status == BuildStatus::Stopped {
            s.reason = Some("the build's process is gone".into());
        }
    }
    Some(s)
}

async fn status(ctx: &Ctx, id: &str, log_dir: Option<PathBuf>) -> anyhow::Result<i32> {
    check_build_id(id)?;
    let cfg = ctx.load_config().ok();
    // A builder writes its local final before confirming wake and committing the run.
    if let Some(d) = find_local(id, log_dir, cfg.as_ref()).filter(|d| local_run(d)) {
        if let Some(local) = store::read_status(&d).filter(|s| !s.status.is_final())
            && let Some(cfg) = &cfg
            && let Ok(bus) = Bus::connect(cfg).await
            && let Ok(Some(run)) = store::run_get(&bus, id).await
            && hgl_ai_build::orphan::is_orphan_stop(&run)
            && run.host == local.host
            && run.started_at == local.started_at
        {
            print_summary(ctx, &run);
            return Ok(EXIT_OK);
        }
        match local_status(&d) {
            Some(s) => print_summary(ctx, &s),
            None if local_process_gone(&d) => {
                eprintln!(
                    "build {id}: stopped before writing a summary; see {}",
                    d.join("run.out").display()
                );
                return Ok(EXIT_FAIL);
            }
            None => println!("build {id}: starting (log {})", d.display()),
        }
        return Ok(EXIT_OK);
    }
    let (_, bus) = connect(ctx).await?;
    match store::run_get(&bus, id).await? {
        Some(mut s) => {
            if !s.status.is_final()
                && bus
                    .builders()
                    .await?
                    .iter()
                    .any(|b| b.label == s.host && !b.power.awake())
            {
                s.status = BuildStatus::Paused;
            }
            print_summary(ctx, &s);
            Ok(EXIT_OK)
        }
        None => {
            eprintln!("hgl-ai: no build {id} here or on the hub");
            Ok(EXIT_FAIL)
        }
    }
}

async fn wait(
    ctx: &Ctx,
    id: &str,
    timeout: Option<Duration>,
    log_dir: Option<PathBuf>,
) -> anyhow::Result<i32> {
    check_build_id(id)?;
    let cfg = ctx.load_config().ok();
    let deadline = timeout.map(|t| Instant::now() + t);
    // A builder's run on this host is waited for as from anywhere: its receipt, or the
    // hub's copy.
    if let Some(d) = find_local(id, log_dir, cfg.as_ref()).filter(|d| local_run(d)) {
        loop {
            if let Some(s) = local_status(&d).filter(|s| s.status.is_final()) {
                print_summary(ctx, &s);
                return Ok(s.status.exit_code());
            }
            if store::read_status(&d).is_none() && local_status(&d).is_none() {
                let pid: i32 = std::fs::read_to_string(d.join("pid"))
                    .ok()
                    .and_then(|p| p.trim().parse().ok())
                    .unwrap_or(0);
                if !pid_alive(pid) {
                    bail!(
                        "build {id} ended without a summary; see {}",
                        d.join("run.out").display()
                    );
                }
            }
            if deadline.is_some_and(|t| Instant::now() >= t) {
                eprintln!("hgl-ai: build {id} has not ended");
                return Ok(EXIT_FAIL);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let (_, bus) = connect(ctx).await?;
    // A build that ended before we asked still has its receipt in the stream.
    match wait_remote(&bus, id, None, timeout).await? {
        Some(s) => {
            print_summary(ctx, &s);
            Ok(s.status.exit_code())
        }
        None => {
            if let Some(s) = store::run_get(&bus, id).await? {
                print_summary(ctx, &s);
            }
            eprintln!("hgl-ai: build {id} has not ended");
            Ok(EXIT_FAIL)
        }
    }
}

pub(super) fn queue_line(depth: &std::collections::BTreeMap<Platform, u32>) -> String {
    let counts = depth
        .iter()
        .map(|(p, n)| format!("{p} {n}"))
        .collect::<Vec<_>>();
    format!("Queued builds by platform  {}", counts.join(", "))
}

async fn list_flakes(ctx: &Ctx, repo: Option<&str>) -> anyhow::Result<i32> {
    use hgl_ai_build::flakes::{Window, rates};
    let (_, bus) = connect(ctx).await?;
    let rows = rates(&bus, repo, Window::LastWeek(chrono::Utc::now())).await?;
    if !ctx.json {
        println!("repository platform step flakes/runs rate (7 days)");
    }
    for rate in rows {
        if ctx.json {
            let mut row = serde_json::to_value(&rate)?;
            row["percent"] = serde_json::json!(rate.percent());
            println!("{row}");
        } else {
            println!(
                "{} {} {} {}/{} {:.2}%{}",
                rate.repo,
                rate.platform,
                rate.step,
                rate.flakes,
                rate.runs,
                rate.percent(),
                if rate.move_to_integration {
                    " move to the integration tier"
                } else {
                    ""
                }
            );
        }
    }
    Ok(EXIT_OK)
}

async fn list(ctx: &Ctx, repo: Option<String>, failed: bool, limit: usize) -> anyhow::Result<i32> {
    let (_, bus) = connect(ctx).await?;
    if !ctx.json {
        let depth = request::queue_depth(&bus, &bus.builders().await?).await?;
        if !depth.is_empty() {
            println!("{}", queue_line(&depth));
        }
    }
    for s in store::runs(&bus, repo.as_deref(), failed, limit).await? {
        if ctx.json {
            println!("{}", serde_json::to_string(&s)?);
            continue;
        }
        let placement = s.placement();
        let head = s
            .head
            .as_deref()
            .map(|h| &h[..h.len().min(8)])
            .unwrap_or("-");
        let place = s
            .queue_position
            .filter(|_| s.status == BuildStatus::Queued)
            .map(|n| format!(" #{n}"))
            .unwrap_or_default();
        let source = s
            .source_head
            .as_deref()
            .map(|h| format!(" source {h}"))
            .unwrap_or_default();
        let tree = s
            .tree
            .as_deref()
            .map(|t| format!(" tree {t}"))
            .unwrap_or_default();
        let reused = s
            .reused
            .as_ref()
            .map(|u| format!(" reused {}", u.from))
            .unwrap_or_default();
        let placement = placement
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        println!(
            "{} {} {head} {}/{} {}{place} {} errors {} failed {}{source}{tree}{reused}{placement}",
            s.id,
            s.repo,
            s.host,
            s.platform,
            s.status,
            summary::ms(s.wall_ms_at(chrono::Utc::now())),
            s.errors_total,
            s.tests.failed
        );
    }
    Ok(EXIT_OK)
}

async fn log(
    ctx: &Ctx,
    id: &str,
    step: Option<String>,
    bytes: Option<String>,
    redact: bool,
    log_dir: Option<PathBuf>,
) -> anyhow::Result<i32> {
    check_build_id(id)?;
    let cfg = ctx.load_config().ok();
    let hint = || {
        format!(
            "reading build {id} log (use --log-dir DIR on the build host for moved logs, or rerun the build if they expired)"
        )
    };
    let explicit = log_dir.is_some();
    let data = if let Some(dir) = find_local(id, log_dir, cfg.as_ref()) {
        let s = hgl_ai_build::log::local_summary(&dir)
            .context("build has no summary")
            .with_context(hint)?;
        let local = || {
            if redact {
                hgl_ai_build::log::read_redacted(&dir, &s, step.as_deref(), bytes.as_deref())
            } else {
                hgl_ai_build::log::read(&dir, &s, step.as_deref(), bytes.as_deref())
            }
        };
        if explicit || !s.builder_job {
            local()
        } else if step
            .as_deref()
            .is_some_and(|name| name.starts_with("attempt-") && name.contains('/'))
            && let Ok(data) = local()
        {
            // A retained numbered log is unambiguous even after the hub
            // drops its attempt from the bounded history.
            Ok(data)
        } else {
            // A former builder's status cannot tell us who ran later steps.
            let (cfg, bus) = connect(ctx).await?;
            match store::run_get(&bus, id).await? {
                Some(current) => {
                    let owner = hgl_ai_build::log::owner(&current, step.as_deref());
                    if owner == s.host && current.attempt == s.attempt {
                        local()
                    } else if redact {
                        bail!("redacted excerpts require a local build log");
                    } else {
                        hgl_ai_build::log::request_for_attempt(
                            &bus,
                            sender(&cfg)?,
                            owner,
                            id,
                            current.attempt,
                            step,
                            bytes,
                        )
                        .await
                    }
                }
                None if s.status.is_final() => local(),
                None => Err("the current builder is unknown".into()),
            }
        }
    } else if redact {
        bail!("redacted excerpts require a local build log");
    } else if let Some(data) = cfg
        .as_ref()
        .and_then(|cfg| read_task_log(cfg, id, step.as_deref(), bytes.as_deref()))
    {
        data
    } else {
        let (cfg, bus) = connect(ctx).await?;
        let s = store::run_get(&bus, id)
            .await?
            .context("build log is unavailable")
            .with_context(hint)?;
        let owner = hgl_ai_build::log::owner(&s, step.as_deref());
        hgl_ai_build::log::request_for_attempt(
            &bus,
            sender(&cfg)?,
            owner,
            id,
            s.attempt,
            step,
            bytes,
        )
        .await
    }
    .map_err(anyhow::Error::msg)
    .with_context(hint)?;
    use std::io::Write;
    hgl_ai_output::stdout().write_all(&data)?;
    if !data.ends_with(b"\n") {
        println!();
    }
    Ok(EXIT_OK)
}

/// This host's executor for `platform`: its own, or a remote it drives (borrowing the
/// proxy's connection when the builder runs).
fn executor_for(cfg: &Config, platform: Platform) -> anyhow::Result<(Arc<dyn Executor>, String)> {
    if cfg.builder.local && Platform::current() == Some(platform) {
        let root = cfg.work_root()?.join("builder");
        return Ok((
            Arc::new(
                Local::new(root, cfg.builder.sdk.clone(), Git::default())
                    .proxy_port(cfg.egress.proxy_port),
            ),
            cfg.host.clone(),
        ));
    }
    let Some(r) = cfg.builder.remote.iter().find(|r| r.platform == platform) else {
        bail!(
            "this host has no {platform} builder (no [[builder.remote]] with platform = \"{platform}\")"
        );
    };
    ssh::supported(platform)?;
    let label = r.label(&cfg.host);
    let dialect =
        ssh::Dialect::parse(&r.shell).ok_or_else(|| anyhow::anyhow!("shell {:?}", r.shell))?;
    let conn = ssh::Conn::borrowed(
        &label,
        &r.ssh,
        hgl_ai_build::service::ssh_program(),
        &cfg.data_dir()?.join("builder").join("ssh"),
        dialect,
    )?;
    conn.connect()
        .map_err(|e| anyhow::anyhow!("{label}: {e}"))?;
    Ok((
        Arc::new(ssh::Ssh::new(
            platform,
            dialect,
            &r.work_dir,
            r.sdk.clone(),
            conn,
        )),
        label,
    ))
}

fn shell_checkout(
    cfg: &Config,
    author: hgl_ai_config::CommitIdentity,
    id: String,
    repo: String,
    head: String,
    a: &ShellArgs,
) -> Checkout {
    Checkout {
        author,
        train_base: Vec::new(),
        id,
        url: super::builder::configured_clone_url(cfg, &repo),
        repo,
        head,
        base: a.base.clone(),
        issue: a.issue,
        shell: true,
        slot: None,
        worktree: None,
    }
}

async fn shell(ctx: &Ctx, a: ShellArgs) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    super::client::require_legacy_mode(&cfg)?;
    let src = source_dir(a.dir.clone())?;
    let repo = repo_name(a.repo.clone(), &src)?;
    let head = match &a.head {
        Some(h) => h.clone(),
        None => git_out(&src, &["rev-parse", "HEAD"])
            .ok_or_else(|| anyhow::anyhow!("no commit here; give --head SHA"))?,
    };
    hgl_ai_proto::check_head(&head)?;
    let id = new_build_id();
    let author = hgl_ai_config::install::InstallProfile::load()?.builder_git;
    let c = shell_checkout(&cfg, author, id, repo, head, &a);
    let cfg2 = cfg.clone();
    let platform = a.platform;
    let code = tokio::task::spawn_blocking(move || -> anyhow::Result<i32> {
        let (exec, label) = executor_for(&cfg2, platform)?;
        let ws = match exec.prepare(&c) {
            Ok(ws) => ws,
            Err(Prep::NotRun(r)) | Err(Prep::Unreachable(r)) => bail!("{label}: {r}"),
        };
        eprintln!(
            "hgl-ai: checkout of {} at {} on {label}: {}; removed when the shell ends",
            c.repo,
            &c.head[..12],
            ws.src
        );
        let mut env = driver::build_env(&c.id, &ws);
        for n in exec.sdk_names() {
            if let Some(p) = exec.sdk(&n) {
                env.push((sdk_var(&n), p));
            }
        }
        let code = exec.shell(&ws, &env);
        if let Err(e) = exec.cleanup(&ws) {
            eprintln!("hgl-ai: removing the checkout: {e:?}");
        }
        Ok(code?)
    })
    .await
    .context("the shell stopped")??;
    Ok(code)
}

/// A tracked path for output: as it is, unless it holds a control or replacement character.
fn display_path(p: &str) -> String {
    if p.chars()
        .any(|c| c.is_control() || c == char::REPLACEMENT_CHARACTER)
    {
        format!("{p:?}")
    } else {
        p.to_owned()
    }
}

/// The tracked files of `dir` that no step's `paths` and no `inert` pattern of `recipe`
/// matches (hgl-ai#1742).
fn unnamed_files(dir: &Path, recipe: &Recipe) -> anyhow::Result<Vec<String>> {
    let out = Git::default()
        .output(dir, recipe.unnamed_files_args())
        .with_context(|| format!("git ls-files in {}", dir.display()))?;
    if !out.ok {
        bail!("git ls-files in {} failed", dir.display());
    }
    Ok(out
        .stdout
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .collect())
}

fn recipe_unnamed(ctx: &Ctx, dir: &Path, file: &Path, strict: bool) -> anyhow::Result<i32> {
    let text = std::fs::read_to_string(file).with_context(|| format!("{}", file.display()))?;
    let recipe = Recipe::parse(&text).with_context(|| format!("{}", file.display()))?;
    let unnamed = unnamed_files(dir, &recipe)?;
    let ok = !strict || unnamed.is_empty();
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": ok,
                "enforced": recipe.inert.is_some(),
                "unnamed": unnamed,
            }))?
        );
    } else {
        for f in &unnamed {
            println!("{}", display_path(f));
        }
        if unnamed.is_empty() {
            println!("every tracked file is named by a step or an inert pattern");
        } else if recipe.inert.is_none() {
            eprintln!("hgl-ai: the recipe has no `inert` list: these files select no step");
        }
    }
    Ok(if ok { EXIT_OK } else { EXIT_FAIL })
}

fn warn_old_readers(readers: &[preflight::OldReader]) {
    if !readers.is_empty() {
        eprintln!(
            "hgl-ai: warning: activated with --allow-old-readers despite:\n{}",
            preflight::reader_diagnostics(readers)
        );
    }
}

async fn recipe(ctx: &Ctx, a: RecipeArgs) -> anyhow::Result<i32> {
    if let RecipeCmd::Check {
        tracked: Some(dir),
        recipe: Some(file),
        strict,
        ..
    } = &a.cmd
    {
        return recipe_unnamed(ctx, &std::path::absolute(dir)?, file, *strict);
    }
    let (cfg, bus) = connect(ctx).await?;
    let repo_or = |r: Option<String>| -> anyhow::Result<String> {
        let src = source_dir(None)?;
        repo_name(r, &src)
    };
    match a.cmd {
        RecipeCmd::Show { repo, rev } => {
            let repo = repo_or(repo)?;
            let Some(s) = store::recipe_get(&bus, &repo, rev).await? else {
                eprintln!(
                    "hgl-ai: no recipe for {repo}{}",
                    rev.map(|r| format!(" at revision {r}")).unwrap_or_default()
                );
                return Ok(EXIT_FAIL);
            };
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "repo": repo,
                        "key": s.key,
                        "revision": s.revision,
                        "imported_by": s.imported_by(),
                        "head": s.head(),
                        "pr": s.pr(),
                        "source_repo": s.source_repo(),
                        "text": s.text,
                    })
                );
            } else {
                eprintln!("# {} revision {}", s.key, s.revision);
                print!("{}", s.text);
            }
        }
        RecipeCmd::Export { repo, output } => {
            let repo = repo_or(repo)?;
            let Some(s) = store::recipe_get(&bus, &repo, None).await? else {
                eprintln!("hgl-ai: no recipe for {repo}");
                return Ok(EXIT_FAIL);
            };
            match output {
                Some(f) => {
                    std::fs::write(&f, &s.text).with_context(|| format!("{}", f.display()))?
                }
                None => print!("{}", s.text),
            }
        }
        RecipeCmd::Import {
            file,
            repo,
            review,
            allow_missing,
            allow_old_readers,
            pr,
            source_repo,
            head,
            imported_by,
        } => {
            if let (Some(pr), Some(head), Some(repo)) = (pr, head, &repo) {
                let request = hgl_ai_gh::review_recipe::PrRecipe {
                    repo: repo.clone(),
                    source_repo,
                    pr,
                    head,
                };
                return import_pr_review(&cfg, &bus, &request, imported_by.as_deref()).await;
            }
            let file = file.context("expected a recipe FILE or --pr")?;
            let text = read_bounded(
                std::fs::File::open(&file).with_context(|| format!("{}", file.display()))?,
                "the recipe",
                hgl_ai_bus::MAX_VALUE_BYTES,
            )?;
            if review
                && bus.credential_role() == Some("seat")
                && std::env::var_os("HGL_AI_TURN").is_some()
            {
                anyhow::ensure!(
                    imported_by.is_none(),
                    "the bridge records the turn's seat; drop --imported-by"
                );
                let (repo, rev) = import_turn_review(&text, repo).await?;
                println!("review-recipe.{repo} revision {rev}");
                return Ok(EXIT_OK);
            }
            let (missing, old_readers) = if review {
                (Vec::new(), Vec::new())
            } else {
                let proposed = Recipe::parse(&text)?;
                let builders = bus.builders().await?;
                let now = chrono::Utc::now().timestamp();
                let old_readers = preflight::check_readers(
                    &proposed.repo,
                    &text,
                    &builders,
                    now,
                    allow_old_readers,
                )
                .map_err(anyhow::Error::msg)?;
                let missing = preflight::missing_tools(&proposed, &builders, now);
                if !missing.is_empty() && !allow_missing {
                    bail!(
                        "recipe {} was not activated; missing builder tools:\n{}\ninstall the missing tools or rerun with --allow-missing",
                        proposed.repo,
                        preflight::diagnostics(&missing)
                    );
                }
                (missing, old_readers)
            };
            // The host name is no substitute: seats share a host (hgl-ai#866).
            let importer = if review {
                Some(review_importer(imported_by.as_deref(), in_turn())?)
            } else {
                None
            };
            let (repo, rev) =
                store::recipe_import(&bus, &text, repo.as_deref(), importer.as_ref()).await?;
            warn_old_readers(&old_readers);
            if !missing.is_empty() {
                eprintln!(
                    "hgl-ai: warning: activated with --allow-missing despite:\n{}",
                    preflight::diagnostics(&missing)
                );
            }
            let kind = if review { "review-recipe" } else { "recipe" };
            println!("{kind}.{repo} revision {rev}");
        }
        RecipeCmd::Edit {
            repo,
            allow_old_readers,
        } => {
            let repo = repo_or(repo)?;
            let current = store::recipe_get(&bus, &repo, None).await?;
            let text = current.as_ref().map(|s| s.text.clone()).unwrap_or_else(|| {
                format!("repo = \"{repo}\"\n\n[[step]]\nname = \"test\"\nrun = \"make test\"\n")
            });
            let dir = tempfile_dir(&cfg)?;
            let f = dir.join(format!("{repo}.toml"));
            std::fs::write(&f, &text)?;
            let editor = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "vi".into());
            loop {
                let st = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(format!("{editor} \"$1\""))
                    .arg("sh")
                    .arg(&f)
                    .status()?;
                if !st.success() {
                    bail!("the editor failed; nothing stored");
                }
                let new = std::fs::read_to_string(&f)?;
                if new == text {
                    println!("unchanged");
                    break;
                }
                if let Err(error) = Recipe::parse(&new) {
                    eprintln!("hgl-ai: {error}; edit again (an unchanged file stops)");
                    continue;
                }
                let readers = preflight::check_readers(
                    &repo,
                    &new,
                    &bus.builders().await?,
                    chrono::Utc::now().timestamp(),
                    allow_old_readers,
                )
                .map_err(|error| anyhow::anyhow!("{error}\ndraft saved at {}", f.display()))?;
                match store::recipe_put(&bus, &new, Some(&repo)).await {
                    Ok((repo, rev)) => {
                        warn_old_readers(&readers);
                        println!("recipe.{repo} revision {rev}");
                        break;
                    }
                    Err(e) => {
                        eprintln!("hgl-ai: {e}; edit again (an unchanged file stops)");
                        if std::fs::read_to_string(&f)? == text {
                            break;
                        }
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        RecipeCmd::History { repo } => {
            let repo = repo_or(repo)?;
            for (rev, t) in store::recipe_history(&bus, &repo).await? {
                let when = chrono::DateTime::from_timestamp(t, 0)
                    .map(hgl_ai_proto::utc_stamp)
                    .unwrap_or_default();
                println!("{rev} {when}");
            }
        }
        RecipeCmd::Activate {
            source_repo,
            merge_sha,
            allow_missing,
            allow_old_readers,
        } => {
            let source_cfg = super::doctor::recipe_source_config()?;
            let source_cfg = source_cfg.as_ref().unwrap_or(&cfg);
            anyhow::ensure!(
                source_cfg.github.repos.contains(&source_repo),
                "expected a configured repository: {source_repo}"
            );
            let (settings, gh) = super::doctor::recipe_source_client(source_cfg, &source_repo)?;
            let forge = hgl_ai_gh::forge::for_repo(&gh, &settings, &source_repo)
                .map_err(super::gh::lift)?;
            let report = hgl_ai_gh::repo_config::activate_recipes(
                &forge,
                &settings,
                &bus,
                &source_repo,
                &merge_sha,
                hgl_ai_gh::repo_config::RecipeOverrides {
                    allow_missing,
                    allow_old_readers,
                },
            )
            .await
            .map_err(super::gh::lift)?;
            warn_old_readers(&report.old_readers);
            if !report.missing_tools.is_empty() {
                eprintln!(
                    "hgl-ai: warning: activated with --allow-missing despite:\n{}",
                    preflight::diagnostics(&report.missing_tools)
                );
            }
            if ctx.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if report.imported.is_empty() {
                println!(
                    "unchanged ({} {})",
                    report.source_repo,
                    hgl_ai_gh::short(&report.merge)
                );
            } else {
                let main_suffix = report
                    .main
                    .as_deref()
                    .map(|m| format!(", main {}", hgl_ai_gh::short(m)))
                    .unwrap_or_default();
                for item in &report.imported {
                    println!(
                        "{} revision {} (merge {}{main_suffix})",
                        item.key,
                        item.revision,
                        hgl_ai_gh::short(&report.merge),
                    );
                }
            }
        }
        RecipeCmd::Check { repo, .. } => {
            let active = match repo {
                Some(repo) => {
                    let key = hgl_ai_proto::build::recipe_key(&repo);
                    let Some(entry) = bus.build_get(&key).await? else {
                        if ctx.json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "ok": false,
                                    "error": format!("no active recipe for {repo}"),
                                }))?
                            );
                        } else {
                            eprintln!("hgl-ai: no recipe for {repo}");
                        }
                        return Ok(EXIT_FAIL);
                    };
                    vec![hgl_ai_install::hub::ActiveRecipe {
                        repo,
                        content: entry.value,
                        revision: entry.revision,
                    }]
                }
                None => {
                    let mut recipes = Vec::new();
                    for key in bus.build_keys("recipe.").await? {
                        let Some(entry) = bus.build_get(&key).await? else {
                            continue;
                        };
                        recipes.push(hgl_ai_install::hub::ActiveRecipe {
                            repo: key["recipe.".len()..].to_string(),
                            content: entry.value,
                            revision: entry.revision,
                        });
                    }
                    recipes
                }
            };
            if active.is_empty() {
                if ctx.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "recipes": [],
                        }))?
                    );
                } else {
                    println!("no active recipes");
                }
                return Ok(EXIT_OK);
            }
            let mut results = Vec::with_capacity(active.len());
            let sources = super::doctor::PortFiles::for_recipe_check();
            for item in &active {
                results
                    .push(hgl_ai_install::doctor::check_active_recipe(&cfg, item, &sources).await);
            }
            let all_ok = results
                .iter()
                .all(|r| r.status == hgl_ai_install::doctor::RecipeStatus::Match);
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": all_ok,
                        "recipes": results,
                    }))?
                );
            } else {
                for r in &results {
                    println!("{}", r.into_doctor_check().line());
                }
            }
            return Ok(if all_ok { EXIT_OK } else { EXIT_FAIL });
        }
    }
    Ok(EXIT_OK)
}

/// A scratch directory for the editor: under the task's `tmp/`, else the data directory.
fn tempfile_dir(cfg: &Config) -> anyhow::Result<PathBuf> {
    let base = task_dir()
        .map(|t| t.join("tmp"))
        .filter(|t| t.is_dir())
        .unwrap_or_else(|| data_dir(Some(cfg)).join("tmp"));
    std::fs::create_dir_all(&base)?;
    // A refused draft survives the command. A later editor must never reuse it.
    Ok(tempfile::Builder::new()
        .prefix("hgl-ai-recipe-")
        .tempdir_in(base)?
        .keep())
}

#[cfg(test)]
mod tests {
    use super::*;

    use hgl_ai_proto::build::BuilderRecord;

    fn local_origin_git(
        src: &'static str,
        root: &'static str,
        source: &'static str,
        repo_origin: &'static str,
    ) -> impl Fn(&str, &[&str]) -> Option<String> {
        move |dir, args| match args {
            ["rev-parse", "--show-toplevel"] if dir == src => Some(root.to_owned()),
            ["rev-parse", "--show-prefix"] if dir == root || dir == source => Some(String::new()),
            ["rev-parse", "--is-inside-git-dir"] if dir == root || dir == source => {
                Some("false".to_owned())
            }
            ["remote", "get-url", "origin"] if dir == root => Some(source.to_owned()),
            ["remote", "get-url", "origin"] if dir == source => Some(repo_origin.to_owned()),
            _ => None,
        }
    }

    /// hgl-ai#2219: outside a task, build run infers its recipe repository through a
    /// local-path origin rather than the origin path's basename.
    #[test]
    fn repo_inference_resolves_a_local_path_origin() {
        let git = local_origin_git(
            "/work/review/src/nested",
            "/work/review",
            "/work/source-cache",
            "https://forge.example.test/owner/hgl-ai.git",
        );
        assert_eq!(
            repo_name_with(None, None, Path::new("/work/review/src/nested"), &git).unwrap(),
            "hgl-ai"
        );
    }

    /// hgl-ai#2219: the worktree pre-export guard resolves from the enclosing checkout
    /// root and through its local-path origin, including for a subdirectory.
    #[test]
    fn worktree_guard_resolves_a_local_origin_from_a_subdirectory() {
        let git = local_origin_git(
            "/work/review/src/nested",
            "/work/review",
            "/work/source-cache",
            "https://forge.example.test/owner/hgl-ai.git",
        );
        for dir in ["/work/review/src/nested", "/work/review"] {
            assert_eq!(
                worktree_repo_mismatch("hgl-ai", "hgl-ai", Path::new(dir), &git),
                None,
                "{dir}"
            );
        }
        let core = local_origin_git(
            "/work/review/src/nested",
            "/work/review",
            "/work/source-cache",
            "https://forge.example.test/owner/hgl_core.git",
        );
        let why = worktree_repo_mismatch(
            "hgl-ai",
            "hgl-ai",
            Path::new("/work/review/src/nested"),
            &core,
        )
        .expect("cross-repository checkout is refused");
        assert!(why.contains("hgl_core"), "{why}");
    }

    /// hgl-ai#2219: a worktree root that ends in a space is not trimmed; the guard
    /// compares the exact checkout path to the requested repository.
    #[test]
    fn worktree_guard_preserves_a_trailing_space_checkout_path() {
        let git = |dir: &str, args: &[&str]| match args {
            ["rev-parse", "--show-toplevel"] if dir == "/work/core checkout " => {
                Some("/work/core checkout \n".to_owned())
            }
            ["rev-parse", "--show-prefix"] if dir == "/work/core checkout " => Some(String::new()),
            ["rev-parse", "--is-inside-git-dir"] if dir == "/work/core checkout " => {
                Some("false".to_owned())
            }
            ["remote", "get-url", "origin"] if dir == "/work/core checkout " => {
                Some("https://forge.example.test/owner/hgl_core.git".to_owned())
            }
            _ => None,
        };
        let why =
            worktree_repo_mismatch("hgl-ai", "hgl-ai", Path::new("/work/core checkout "), &git)
                .expect("the trailing-space checkout is a mismatch");
        assert!(why.contains("hgl_core"), "{why}");
    }

    /// hgl-ai#2219: a literal trailing carriage return in a Unix checkout name is
    /// preserved; only Git's LF delimiter is stripped.
    #[test]
    fn worktree_guard_preserves_a_trailing_carriage_return_path() {
        let git = |dir: &str, args: &[&str]| match args {
            ["rev-parse", "--show-toplevel"] if dir == "/work/core checkout\r" => {
                Some("/work/core checkout\r\n".to_owned())
            }
            ["rev-parse", "--show-prefix"] if dir == "/work/core checkout\r" => Some(String::new()),
            ["rev-parse", "--is-inside-git-dir"] if dir == "/work/core checkout\r" => {
                Some("false".to_owned())
            }
            ["remote", "get-url", "origin"] if dir == "/work/core checkout\r" => {
                Some("https://forge.example.test/owner/hgl_core.git".to_owned())
            }
            _ => None,
        };
        let why =
            worktree_repo_mismatch("hgl-ai", "hgl-ai", Path::new("/work/core checkout\r"), &git)
                .expect("the trailing-carriage-return checkout is a mismatch");
        assert!(why.contains("hgl_core"), "{why}");
    }

    #[test]
    fn only_the_requester_controller_and_console_can_cancel() {
        let allowed = |role, seat| may_cancel(role, &Seat::new(seat).unwrap(), Some("w1"));
        assert!(allowed(Some("seat"), "w1"));
        assert!(allowed(Some("controller"), "chief"));
        assert!(allowed(Some("console"), "ops"));
        let ahead = |role| {
            may_cancel(
                Some(role),
                &Seat::new("controller").unwrap(),
                Some("hub, ahead"),
            )
        };
        assert!(ahead("controller") && ahead("console"));
        assert!(!ahead("seat") && !ahead("controller-bridge"));
        for seat in ["w10", "controller", "operator", "console"] {
            assert!(!allowed(Some("seat"), seat));
            assert!(!allowed(None, seat));
        }
        assert!(!may_cancel(
            Some("seat"),
            &Seat::new("coord").unwrap(),
            Some("coord, at Ready")
        ));
    }

    #[test]
    fn the_controller_and_operator_can_cancel_the_coordinators_builds() {
        let landing = Landing {
            controller: Some(Seat::new("chief").unwrap()),
            coord: Some(Seat::new("hub").unwrap()),
        };
        let allowed = |seat, requester| landing.may_cancel(&Seat::new(seat).unwrap(), requester);
        for requester in ["hub", "hub, ahead", "hub, at Ready"] {
            assert!(allowed("chief", Some(requester)), "{requester}");
            assert!(allowed("operator", Some(requester)), "{requester}");
            assert!(!allowed("w1", Some(requester)), "{requester}");
            assert!(!allowed("controller", Some(requester)), "{requester}");
        }
        for requester in [Some("w1"), Some("hubble"), Some("hub,ahead"), None] {
            assert!(!allowed("chief", requester), "{requester:?}");
            assert!(!allowed("operator", requester), "{requester:?}");
        }
        let unknown = Landing {
            coord: None,
            ..landing
        };
        assert!(!unknown.may_cancel(&Seat::new("chief").unwrap(), Some("hub, ahead")));
    }

    #[test]
    fn a_turn_cannot_name_the_seat_its_review_import_records() {
        let refused = review_importer(Some("controller"), true).unwrap_err();
        assert!(
            refused.to_string().contains("drop --imported-by"),
            "{refused}"
        );
        // The landing helper's own run is no turn: it records the seat it was given.
        assert_eq!(
            review_importer(Some("controller"), false).unwrap().as_str(),
            "controller"
        );
        assert!(review_importer(Some("Not A Seat"), false).is_err());
    }

    #[test]
    fn a_pinned_revision_without_steps_runs_every_step_for_the_platform() {
        let recipe = Recipe::parse(
            "repo = 'demo'\n\
             [[step]]\nname = 'both'\nrun = 'true'\n\
             [[step]]\nname = 'linux-only'\nrun = 'true'\nplatforms = ['linux']\n\
             [[step]]\nname = 'mac-command'\nrun.macos = 'true'\n\
             [[step]]\nname = 'last'\nrun = 'true'\n",
        )
        .unwrap();
        let named = Some(vec!["last".to_string()]);
        let select = |steps: Option<Vec<String>>, rev, platform| {
            revision_steps(steps, rev, &recipe, platform).map_err(|e| e.to_string())
        };
        assert_eq!(
            select(None, Some(7), Some(Platform::Linux))
                .unwrap()
                .unwrap(),
            ["both", "linux-only", "last"]
        );
        assert_eq!(
            select(None, Some(7), Some(Platform::Macos))
                .unwrap()
                .unwrap(),
            ["both", "mac-command", "last"]
        );
        // Named steps stand, and an unpinned run keeps its trigger's selection.
        assert_eq!(
            select(named.clone(), Some(7), Some(Platform::Linux)).unwrap(),
            named
        );
        assert_eq!(select(None, None, Some(Platform::Linux)).unwrap(), None);
        assert_eq!(select(named.clone(), None, None).unwrap(), named);
        assert!(select(None, Some(7), None).unwrap_err().contains("--steps"));
        assert_eq!(
            select(None, Some(7), Some(Platform::Windows))
                .unwrap()
                .unwrap(),
            ["both", "last"]
        );
        let linux_only = Recipe::parse(
            "repo = 'demo'\n[[step]]\nname = 'l'\nrun = 'true'\nplatforms = ['linux']\n",
        )
        .unwrap();
        let windows = revision_steps(None, Some(7), &linux_only, Some(Platform::Windows))
            .unwrap_err()
            .to_string();
        assert!(
            windows.contains("revision 7 has no step for windows"),
            "{windows}"
        );
    }

    fn signal_summary() -> Summary {
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": "test", "repo": "test", "host": "local",
            "platform": "linux", "executor": "local", "status": "running",
            "started_at": "", "log_dir": "", "steps": []
        }))
        .unwrap()
    }

    fn signal_step(
        name: &str,
        status: StepStatus,
        exit: Option<i32>,
    ) -> hgl_ai_proto::build::StepSummary {
        let mut step = hgl_ai_proto::build::StepSummary::new(name, status);
        step.exit = exit;
        step
    }

    #[test]
    fn interrupted_step_with_parsed_failures_stays_failed() {
        for tests in [false, true] {
            let mut s = signal_summary();
            let mut state = TurnSignal::default();
            s.steps.push(signal_step("a", StepStatus::Running, None));
            state.progress(&s);
            state.pending.store(TERM_SIGNAL, Ordering::SeqCst);
            state.record_pending_signal(TURN_SIGNALS);
            s.steps[0] = signal_step("a", StepStatus::Stopped, Some(143));
            if tests {
                s.tests.failed = 1;
            } else {
                s.steps[0].errors = 1;
            }
            state.progress(&s);
            mark_turn_interruption(&mut s, &state);
            assert_eq!(s.steps[0].status, StepStatus::Fail);
            assert_eq!(s.status, BuildStatus::Fail);
        }
    }

    #[test]
    fn signal_marks_only_the_step_running_at_the_time() {
        let mut s = signal_summary();
        let mut state = TurnSignal::default();
        s.steps
            .push(signal_step("first", StepStatus::Fail, Some(143)));
        state.progress(&s);
        s.steps
            .push(signal_step("second", StepStatus::Running, None));
        state.progress(&s);
        state.pending.store(TERM_SIGNAL, Ordering::SeqCst);
        state.record_pending_signal(TURN_SIGNALS);
        s.steps[1] = signal_step("second", StepStatus::Fail, Some(143));
        state.progress(&s);
        mark_turn_interruption(&mut s, &state);
        assert_eq!(s.steps[0].status, StepStatus::Fail);
        assert_eq!(s.steps[1].status, StepStatus::Stopped);
        assert_eq!(s.status, BuildStatus::Fail);
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn step_reaped_before_turn_signal_task_runs() {
        const CHILD: &str = "HGL_AI_TEST_LATE_TURN_SIGNAL";
        if std::env::var_os(CHILD).is_none() {
            // Isolate the process-wide signal handlers from the other tests.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cmd::build::tests::step_reaped_before_turn_signal_task_runs",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap()
            .block_on(async {
                // With no await, the Tokio signal task cannot run while the driver reports
                // the exit. Raise delivers SIGTERM to this thread before returning.
                let cancel = Cancel::default();
                let state = cancel_on_signal(cancel.clone(), Duration::ZERO).unwrap();
                let mut state = state.lock().unwrap();
                let mut s = signal_summary();
                s.steps
                    .push(signal_step("first", StepStatus::Fail, Some(143)));
                state.progress(&s);
                s.steps
                    .push(signal_step("second", StepStatus::Running, None));
                state.progress(&s);
                // SAFETY: this subprocess installed the SIGTERM handler above.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                assert!(!cancel.is_cancelled());
                s.steps[1] = signal_step("second", StepStatus::Fail, Some(143));
                assert!(state.progress(&s));
                assert!(!state.record_pending_signal(TURN_SIGNALS));
                mark_turn_interruption(&mut s, &state);
                assert_eq!(s.steps[0].status, StepStatus::Fail);
                assert_eq!(s.steps[1].status, StepStatus::Stopped);
                assert_eq!(s.status, BuildStatus::Fail);
            });
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn exit_143_without_parent_signal_stays_failed() {
        let mut s = signal_summary();
        let mut state = TurnSignal {
            term_wait: Duration::from_millis(10),
            ..TurnSignal::default()
        };
        s.steps.push(signal_step("a", StepStatus::Running, None));
        state.progress(&s);
        s.steps[0] = signal_step("a", StepStatus::Fail, Some(143));
        let started = Instant::now();
        assert!(!state.progress(&s));
        assert!(started.elapsed() >= state.term_wait);
        mark_turn_interruption(&mut s, &state);
        assert_eq!(s.steps[0].status, StepStatus::Fail);
        assert_eq!(s.status, BuildStatus::Fail);
    }

    #[test]
    fn exit_143_with_a_diagnostic_still_matches_the_turn_signal() {
        let mut s = signal_summary();
        let mut state = TurnSignal {
            term_wait: Duration::from_millis(10),
            ..TurnSignal::default()
        };
        s.steps.push(signal_step("a", StepStatus::Running, None));
        state.progress(&s);
        s.steps[0] = signal_step("a", StepStatus::Fail, Some(143));
        // The macOS seatbelt runner records a diagnostic for every non-zero exit.
        s.steps[0].reason = Some("Seatbelt builder-step: ended".into());
        state.pending.store(TERM_SIGNAL, Ordering::SeqCst);
        assert!(state.progress(&s));
        mark_turn_interruption(&mut s, &state);
        assert_eq!(s.steps[0].status, StepStatus::Stopped);
        assert_eq!(s.status, BuildStatus::Stopped);
    }

    #[test]
    fn signal_after_passing_step_keeps_build_passed() {
        let mut s = signal_summary();
        let mut state = TurnSignal::default();
        s.steps.push(signal_step("a", StepStatus::Running, None));
        state.progress(&s);
        s.steps[0] = signal_step("a", StepStatus::Pass, Some(0));
        state.progress(&s);
        state.pending.store(TERM_SIGNAL, Ordering::SeqCst);
        state.record_pending_signal(TURN_SIGNALS);
        mark_turn_interruption(&mut s, &state);
        assert_eq!(s.status, BuildStatus::Pass);
    }

    #[test]
    fn interrupted_exit_130_is_stopped() {
        let mut s = signal_summary();
        let mut state = TurnSignal::default();
        s.steps.push(signal_step("a", StepStatus::Running, None));
        state.progress(&s);
        state.pending.store(INT_SIGNAL, Ordering::SeqCst);
        state.record_pending_signal(TURN_SIGNALS);
        s.steps[0] = signal_step("a", StepStatus::Fail, Some(130));
        state.progress(&s);
        mark_turn_interruption(&mut s, &state);
        assert_eq!(s.status, BuildStatus::Stopped);
    }

    #[derive(clap::Parser)]
    struct RunCli {
        #[command(flatten)]
        a: RunArgs,
    }

    /// hgl-ai#2471: a seat other than the controller's asks the coordinator for its gate;
    /// the controller and a command with no seat read the forge themselves.
    #[test]
    fn only_a_seat_that_is_not_the_controller_asks_for_its_gate() {
        let controller = Seat::new("controller").unwrap();
        assert_eq!(
            asking_seat(Some("w44"), &controller),
            Some(Seat::new("w44").unwrap())
        );
        assert_eq!(asking_seat(Some("controller"), &controller), None);
        assert_eq!(asking_seat(Some(""), &controller), None);
        assert_eq!(asking_seat(None, &controller), None);
        assert_eq!(asking_seat(Some("not a seat!"), &controller), None);
    }

    #[test]
    fn blocked_queue_waits_for_the_prefix_and_preserves_its_failure() {
        use hgl_ai_gh::gate::VerdictState::*;
        let result =
            |state, blocked, wait| gate_result(&[("gate".into(), state)], blocked, false, wait);
        let missing = [("gate".into(), Missing(None))];
        assert_eq!(gate_result(&[], true, true, true), None);
        assert_eq!(
            gate_result(&[], true, true, false),
            Some(super::super::EXIT_NOT_READY)
        );
        assert_eq!(
            gate_result(&[], true, false, true),
            Some(super::super::EXIT_NOT_READY)
        );
        assert_eq!(gate_result(&missing, false, true, true), None);
        assert_eq!(
            gate_result(&missing, false, true, false),
            Some(super::super::EXIT_NOT_READY)
        );
        assert_eq!(
            gate_result(&missing, false, false, true),
            Some(super::super::EXIT_NOT_READY)
        );
        assert_eq!(
            gate_result(&[("gate".into(), NotRun("tool".into()))], false, true, true),
            Some(EXIT_FAIL)
        );
        assert_eq!(result(Building("A".into()), true, true), None);
        assert_eq!(
            result(Building("A".into()), true, false),
            Some(super::super::EXIT_NOT_READY)
        );
        assert_eq!(
            result(Pass("A".into()), true, true),
            Some(super::super::EXIT_NOT_READY)
        );
        assert_eq!(result(Fail("A".into()), true, true), Some(EXIT_FAIL));
        assert_eq!(result(Pass("A".into()), false, true), Some(EXIT_OK));
    }

    #[test]
    fn stale_order_wait_ends_with_an_error_naming_the_order() {
        let (hour, second) = (Duration::from_secs(3600), Duration::from_secs(1));
        assert!(!refresh_expired(Duration::ZERO, hour));
        assert!(!refresh_expired(REFRESH_WAIT - second, hour));
        assert!(refresh_expired(REFRESH_WAIT, hour));
        // The overall bound still ends a wait that began just before it.
        assert!(refresh_expired(Duration::ZERO, Duration::ZERO));
        let message = refresh_timeout(
            "hgl-compiler #1908",
            &[1867, 1908],
            REFRESH_WAIT,
            "waiting for the coordinator to refresh its queue",
        );
        assert!(message.contains("hgl-compiler #1908"), "{message}");
        assert!(message.contains("[#1867 #1908]"), "{message}");
        assert!(message.contains("600s"), "{message}");
        assert!(message.contains("refresh its queue"), "{message}");
    }

    #[test]
    fn gate_takes_one_pr_or_a_nonempty_ordered_queue() {
        use clap::Parser;
        #[derive(Parser)]
        struct BuildCli {
            #[command(flatten)]
            args: Args,
        }
        let parse = |args: &[&str]| {
            BuildCli::try_parse_from(
                ["build", "gate", "demo"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        assert!(parse(&["7", "--wait"]).is_ok());
        assert!(parse(&["--ahead", "7", &format!("8@{}", "a".repeat(40)), "--wait"]).is_ok());
        for bad in [
            &[][..],
            &["--ahead"],
            &["7", "--ahead", "8"],
            &["--ahead", "0"],
            &["--ahead", "8@short"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    fn run_args(args: &[&str]) -> RunArgs {
        use clap::Parser as _;
        RunCli::try_parse_from(std::iter::once("run").chain(args.iter().copied()))
            .unwrap()
            .a
    }

    #[test]
    fn detached_measurement_never_falls_back_to_a_snapshot() {
        let mut local = run_args(&["--measurement", "--detach"]);
        assert!(route_pushed_build(&mut local, true).is_err());
        let mut remote = run_args(&["--measurement", "--detach", "--platform", "auto"]);
        route_pushed_build(&mut remote, true).unwrap();
    }

    /// hgl-ai#1797: only an implementor's whole-recipe foreground build in a turn.
    #[test]
    fn holds_turn_applies_to_an_implementors_whole_build_in_a_turn() {
        let whole = run_args(&[]);
        assert!(holds_turn_applies(true, Some("implementor"), &whole));
        assert!(!holds_turn_applies(false, Some("implementor"), &whole));
        assert!(!holds_turn_applies(true, Some("reviewer"), &whole));
        assert!(!holds_turn_applies(true, None, &whole));
        let steps = run_args(&["--steps", "fmt,clippy"]);
        assert!(!holds_turn_applies(true, Some("implementor"), &steps));
        let child = run_args(&["--id", "20261211-120000-abcdef"]);
        assert!(!holds_turn_applies(true, Some("implementor"), &child));
        let detached = run_args(&["--detach"]);
        assert!(!holds_turn_applies(true, Some("implementor"), &detached));
    }

    /// hgl-ai#1797: the line prints only when this host's own builder is registered.
    #[test]
    fn holds_turn_line_names_the_builder_setting_when_the_host_has_a_builder() {
        let Some(platform) = Platform::current() else {
            return;
        };
        let line = holds_turn_line(&[rec("host-a", platform, true, 0)], "host-a");
        assert_eq!(
            line,
            Some(
                "hgl-ai: this build holds the turn; `[builder] worktree = true` sends it to \
                 the builder"
            )
        );
        assert_eq!(holds_turn_line(&[], "host-a"), None);
        assert_eq!(
            holds_turn_line(&[rec("host-b", platform, true, 0)], "host-a"),
            None
        );
        let mut retired = rec("host-a", platform, true, 0);
        retired.state = "retired".into();
        assert_eq!(holds_turn_line(&[retired], "host-a"), None);
    }

    fn rec(label: &str, platform: Platform, reachable: bool, busy: u32) -> BuilderRecord {
        BuilderRecord {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            pid: None,
            projected_bases: true,
            measurement_jobs: true,
            recipe_schema: None,
            power: Default::default(),
            label: label.into(),
            inbox: Seat::new(format!("builder-{label}")).unwrap(),
            platform,
            arch: String::new(),
            image_digest: None,
            executor: "local".into(),
            proxy: None,
            reachable,
            reason: None,
            state: "active".into(),
            slots: 1,
            queue: None,
            change_slots: Vec::new(),
            busy,
            free_gb: None,
            toolchains: Default::default(),
            missing_toolchains: Default::default(),
            sdks: None,
            hgraph_sdk_tags: None,
            provisions: Default::default(),
            updated_at: String::new(),
            restarts: None,
            outgoing: None,
            waiting: None,
            takeover_pending: false,
            step_mode: None,
            remote_boot: None,
            restart_window: None,
        }
    }

    #[test]
    fn explicit_measurement_rejects_a_legacy_builder_before_publish() {
        let mut old = rec("old", Platform::Macos, true, 0);
        old.measurement_jobs = false;
        let mut pinned = vec![old.clone()];
        let error = require_measurement_support(&mut pinned).unwrap_err();
        assert!(error.to_string().contains("--measurement"));
        let mut mixed = vec![old, rec("new", Platform::Macos, true, 1)];
        require_measurement_support(&mut mixed).unwrap();
        assert_eq!(mixed.len(), 1);
        assert_eq!(mixed[0].label, "new");
    }

    #[test]
    fn sleeping_builders_are_excluded_even_by_label() {
        let mut b = rec("b", Platform::Linux, true, 0);
        for p in [
            hgl_ai_proto::Power::Sleeping {
                since: 1,
                grace_until: 3,
            },
            hgl_ai_proto::Power::PresumedAsleep {
                since: 1,
                grace_until: 3,
            },
        ] {
            b.power = p;
            assert!(!b.ready());
            for label in [Some("b"), None] {
                assert!(choose(std::slice::from_ref(&b), Platform::Linux, label, None).is_none());
            }
        }
    }

    #[test]
    fn a_publish_ack_needs_the_selected_lane_to_still_be_draining() {
        let mut selected = rec("a", Platform::Linux, true, 0);
        selected.state = "draining".into();
        assert!(still_draining(&selected, std::slice::from_ref(&selected)));
        assert!(!still_draining(&selected, &[]));
        let mut current = selected.clone();
        current.state = "retired".into();
        assert!(!still_draining(&selected, &[current]));
        let mut replacement = selected.clone();
        replacement.inbox = Seat::new("builder-b").unwrap();
        assert!(!still_draining(&selected, &[replacement]));
    }

    #[test]
    fn chooses_a_ready_builder() {
        let b = vec![
            rec("a", Platform::Linux, true, 1),
            rec("b", Platform::Linux, true, 0),
            rec("c", Platform::Windows, false, 0),
            rec("d", Platform::Linux, false, 0),
        ];
        assert_eq!(choose(&b, Platform::Linux, None, None).unwrap().label, "b");
        assert_eq!(
            choose(&b, Platform::Linux, Some("d"), None).unwrap().label,
            "d"
        );
        assert_eq!(
            choose(&b, Platform::Windows, None, None).unwrap().label,
            "c",
            "an unreachable one holds the job"
        );
        assert!(choose(&b, Platform::Macos, None, None).is_none());
        let mut comparison = b[0].clone();
        comparison.state = "comparison".into();
        comparison.executor = "container".into();
        assert!(
            choose(
                std::slice::from_ref(&comparison),
                Platform::Linux,
                None,
                None
            )
            .is_none()
        );
        assert_eq!(
            choose(&[comparison], Platform::Linux, Some("a"), None)
                .unwrap()
                .executor,
            "container"
        );
        let mut r = b.clone();
        r[1].state = "draining".into();
        assert_eq!(choose(&r, Platform::Linux, None, None).unwrap().label, "a");
    }

    /// hgl-ai#1065: a job goes to the ready builder that holds its change's slot, however
    /// busy, before a less busy one; with no ready holder, to the usual choice (cold).
    #[test]
    fn chooses_the_builder_holding_the_change_slot() {
        use hgl_ai_proto::build::ChangeSlot;
        let mut b = vec![
            rec("a", Platform::Linux, true, 0),
            rec("b", Platform::Linux, true, 1),
        ];
        b[1].slots = 4;
        let slot = ChangeSlot::of("demo", 12, &"a".repeat(40));
        b[1].change_slots.push(slot.clone());
        assert_eq!(choose(&b, Platform::Linux, None, None).unwrap().label, "a");
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&slot))
                .unwrap()
                .label,
            "b"
        );
        let other = ChangeSlot::of("demo", 13, &"a".repeat(40));
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&other))
                .unwrap()
                .label,
            "a",
            "no builder holds it: the least busy, cold"
        );
        let elsewhere = ChangeSlot::of("tool", 12, &"a".repeat(40));
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&elsewhere))
                .unwrap()
                .label,
            "a"
        );
        b[1].busy = 4;
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&slot))
                .unwrap()
                .label,
            "a",
            "the holder is full: a ready one, cold"
        );
        b[0].busy = 1;
        assert_eq!(choose(&b, Platform::Linux, None, None).unwrap().label, "a");
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&slot))
                .unwrap()
                .label,
            "b",
            "none ready: the job waits for the holder"
        );
    }

    /// hgl-ai#1712: a remote lane taking the remote over from the outgoing builder of a
    /// handover is reachable with a slot free, yet starts nothing until its adopted builds
    /// end. A warm job goes to an idle builder of the platform instead; with none, it
    /// queues on that lane.
    #[test]
    fn a_pending_remote_takeover_is_a_fallback_not_a_ready_builder() {
        use hgl_ai_proto::build::ChangeSlot;
        let slot = ChangeSlot::of("demo", 12, &"a".repeat(40));
        let mut promoting = rec("win1", Platform::Windows, true, 1);
        promoting.slots = 2;
        promoting.takeover_pending = true;
        promoting.change_slots.push(slot.clone());
        let idle = rec("win2", Platform::Windows, true, 0);
        assert!(!promoting.ready());
        assert!(idle.ready());
        let both = vec![promoting.clone(), idle];
        for change in [Some(&slot), None] {
            assert_eq!(
                choose(&both, Platform::Windows, None, change)
                    .unwrap()
                    .label,
                "win2",
                "{change:?}"
            );
        }
        assert_eq!(
            choose(
                std::slice::from_ref(&promoting),
                Platform::Windows,
                None,
                Some(&slot)
            )
            .unwrap()
            .label,
            "win1",
            "the only one of the platform: the job waits for it"
        );
        promoting.takeover_pending = false;
        assert_eq!(
            choose(
                &[promoting, rec("win2", Platform::Windows, true, 0)],
                Platform::Windows,
                None,
                Some(&slot)
            )
            .unwrap()
            .label,
            "win1",
            "promoted: the slot holder builds it warm"
        );
    }

    /// A stored non-final summary and a pid that is not alive: what `build status`
    /// reports. Deterministic: pid 0 is never alive, no process or wall clock.
    fn gone_status(steps: Vec<hgl_ai_proto::build::StepSummary>) -> Summary {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pid"), "0\n").unwrap();
        let mut s = signal_summary();
        s.steps = steps;
        std::fs::write(
            dir.path().join(store::STATUS_FILE),
            serde_json::to_vec_pretty(&s).unwrap(),
        )
        .unwrap();
        local_status(dir.path()).unwrap()
    }

    #[test]
    fn gone_build_keeps_an_earlier_failed_step() {
        let s = gone_status(vec![
            signal_step("fail", StepStatus::Fail, Some(1)),
            signal_step("test", StepStatus::Running, None),
        ]);
        // The death stopped the running step; it did not cause the failure.
        assert_eq!(s.status, BuildStatus::Fail);
        assert_eq!(s.steps[0].status, StepStatus::Fail);
        assert_eq!(s.steps[1].status, StepStatus::Stopped);
        assert!(s.reason.is_none());
    }

    #[test]
    fn gone_build_without_a_failure_reports_stopped() {
        let s = gone_status(vec![
            signal_step("a", StepStatus::Pass, Some(0)),
            signal_step("b", StepStatus::Running, None),
        ]);
        assert_eq!(s.status, BuildStatus::Stopped);
        assert_eq!(s.steps[1].status, StepStatus::Stopped);
        assert_eq!(s.reason.as_deref(), Some("the build's process is gone"));
    }

    #[tokio::test(start_paused = true)]
    async fn progress_cannot_delay_a_receipt_or_run_past_the_wait_budget() {
        let budget = Duration::from_secs(3);
        let start = tokio::time::Instant::now();
        let received = with_progress(async { 7 }, std::future::pending(), budget).await;
        assert_eq!(received, 7);
        assert_eq!(start.elapsed(), Duration::ZERO);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let receipt = async { rx.await.unwrap_err() };
        let progress = async {
            std::future::pending::<()>().await;
            drop(tx);
        };
        with_progress(receipt, progress, budget).await;
        assert_eq!(start.elapsed(), budget);
    }

    /// hgl-ai#1530: a job sent and not waited for counts as sent only once the hub records
    /// it; with no record by [`RECORD_WAIT`] the send fails, naming the job and builder.
    #[tokio::test(start_paused = true)]
    async fn a_sent_job_counts_only_once_the_hub_records_it() {
        let id = "20261210-080000-aaaaaa";
        let looks = std::cell::Cell::new(0);
        let start = tokio::time::Instant::now();
        recorded_within(id, "lab1", || {
            looks.set(looks.get() + 1);
            let seen = looks.get() >= 3;
            async move { Ok(seen) }
        })
        .await
        .unwrap();
        assert_eq!(looks.get(), 3);
        assert!(start.elapsed() < RECORD_WAIT);

        let start = tokio::time::Instant::now();
        let e = recorded_within(id, "lab1", || async { Ok(false) })
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(start.elapsed(), RECORD_WAIT);
        assert!(e.contains(&format!("build {id} was sent to lab1")), "{e}");
        assert!(e.contains("no builder recorded it"), "{e}");

        // A failed lookup after the publish keeps what was sent (r23).
        let e = recorded_within(id, "lab1", || async { anyhow::bail!("hub unreachable") })
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(&format!("build {id} was sent to lab1")), "{e}");
        assert!(
            e.contains("looking up its record failed: hub unreachable"),
            "{e}"
        );
        assert!(e.contains("may still start"), "{e}");

        // A lookup still in flight at the deadline ends there; its late answer is not
        // waited for (r23).
        let start = tokio::time::Instant::now();
        let looks = std::cell::Cell::new(0);
        let e = recorded_within(id, "lab1", || {
            looks.set(looks.get() + 1);
            async {
                tokio::time::sleep(Duration::from_secs(45)).await;
                Ok(false)
            }
        })
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(start.elapsed(), RECORD_WAIT, "not past the deadline");
        assert_eq!(looks.get(), 2, "the second lookup crossed the deadline");
        assert!(e.contains("no builder recorded it within 60s"), "{e}");
        assert!(e.contains("may still start"), "{e}");

        // A record found exactly at the deadline, the timer and the answer ready at once,
        // does not count (r23 7715).
        let start = tokio::time::Instant::now();
        let e = recorded_within(id, "lab1", || async {
            tokio::time::sleep(RECORD_WAIT).await;
            Ok(true)
        })
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(start.elapsed(), RECORD_WAIT);
        assert!(e.contains("no builder recorded it within 60s"), "{e}");

        // No lookup starts at or after the deadline: the last poll wakes at it and stops.
        let start = tokio::time::Instant::now();
        let at = std::cell::RefCell::new(Vec::new());
        recorded_within(id, "lab1", || {
            at.borrow_mut().push(start.elapsed());
            async { Ok(false) }
        })
        .await
        .unwrap_err();
        let at = at.into_inner();
        assert_eq!(
            at.len(),
            120,
            "one each {RECORD_POLL:?} before the deadline"
        );
        assert!(at.iter().all(|t| *t < RECORD_WAIT), "{:?}", at.last());
    }

    #[tokio::test(start_paused = true)]
    async fn advisory_drift_check_handles_match_drift_error_and_timeout_without_failing() {
        use hgl_ai_install::doctor::{ForgeFiles, MainBlob, MainFile};

        enum Mode {
            Match,
            Drift,
            Error,
            Hang,
        }
        struct MockFiles(Mode);
        impl ForgeFiles for MockFiles {
            fn main_file<'a>(&'a self, _: &'a Config, _: &'a str, _: &'a str) -> MainFile<'a> {
                match self.0 {
                    Mode::Match => Box::pin(async {
                        Ok(MainBlob {
                            head: "1111111122222222333333334444444455555555".into(),
                            content: Some(b"repo = 'alpha'\n".to_vec()),
                            forge: None,
                        })
                    }),
                    Mode::Drift => Box::pin(async {
                        Ok(MainBlob {
                            head: "1111111122222222333333334444444455555555".into(),
                            content: Some(b"repo = 'alpha'\n# changed\n".to_vec()),
                            forge: None,
                        })
                    }),
                    Mode::Error => Box::pin(async { Err("secret-in-reply".into()) }),
                    Mode::Hang => Box::pin(async { std::future::pending().await }),
                }
            }
        }

        let mut cfg = Config::new("test");
        cfg.github.repos = vec!["hgl-ai".into(), "alpha".into()];
        let active = b"repo = 'alpha'\n";

        assert_eq!(
            advisory_drift_warning(&cfg, "alpha", 7, active, &MockFiles(Mode::Match)).await,
            None
        );
        let warning = advisory_drift_warning(&cfg, "alpha", 7, active, &MockFiles(Mode::Drift))
            .await
            .expect("drift emits warning");
        assert!(warning.contains("recipe.alpha revision 7 differs"));
        assert!(warning.contains("hgl-ai main (11111111)"));

        assert_eq!(
            advisory_drift_warning(&cfg, "alpha", 7, active, &MockFiles(Mode::Error)).await,
            None
        );
        assert_eq!(
            advisory_drift_warning(
                &Config::new("unconfigured"),
                "alpha",
                7,
                active,
                &MockFiles(Mode::Drift)
            )
            .await,
            None
        );
        // Timeout branch on paused Tokio clock: fails open with None.
        let timed = tokio::time::timeout(
            ADVISORY_DRIFT_TIMEOUT,
            advisory_drift_warning(&cfg, "alpha", 7, active, &MockFiles(Mode::Hang)),
        )
        .await;
        assert!(timed.is_err());
    }

    #[test]
    fn local_builder_root_uses_task_dir_or_confined_build_dir() {
        let dir = tempfile::tempdir().unwrap();
        let host_work = dir.path().join("host-work");
        let task = host_work.join("w47/demo-1");
        let build = dir.path().join("custom-build");
        let mut cfg = Config::new("fixture");
        cfg.paths.work_root = host_work.display().to_string();

        assert_eq!(
            local_builder_root(Some(&task), &build, Some(&cfg), true),
            task.join("builder")
        );
        assert_eq!(
            local_builder_root(Some(&task), &build, Some(&cfg), false),
            task.join("builder")
        );
        assert_eq!(
            local_builder_root(None, &build, Some(&cfg), true),
            build.join("hgl-ai-builder")
        );
        assert_eq!(
            local_builder_root(None, &build, Some(&cfg), false),
            host_work.join("builder")
        );
    }

    #[test]
    fn shell_checkout_resolves_forge_url_and_preserves_legacy_fallback() {
        let mut cfg: Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "main"
[forge.profiles.main]
provider = "forgejo"
owner = "forge-owner"
web_base = "https://forge.example.test/forge"
api_base = "https://forge.example.test/forge/api/v1"
clone_url = "https://forge.example.test/forge/{owner}/{repo}.git"
"#,
        )
        .unwrap();
        cfg.github.repos = vec!["demo".into()];
        cfg.validate().unwrap();
        assert_ne!(
            cfg.github.clone_url_for("demo"),
            "https://forge.example.test/forge/forge-owner/demo.git"
        );
        let args = ShellArgs {
            platform: Platform::Linux,
            repo: None,
            dir: None,
            head: None,
            base: None,
            issue: 0,
        };
        let author = hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone();
        let head = "1111111122222222333333334444444455555555".to_string();

        let forge = shell_checkout(
            &cfg,
            author.clone(),
            "20261213-040000-000001".into(),
            "demo".into(),
            head.clone(),
            &args,
        );
        assert_eq!(
            forge.url,
            "https://forge.example.test/forge/forge-owner/demo.git"
        );

        // The forge serves a repository that `github.repos` leaves out (hgl-ai#3756).
        let unlisted = shell_checkout(
            &cfg,
            author.clone(),
            "20261213-040000-000002".into(),
            "unlisted".into(),
            head.clone(),
            &args,
        );
        assert_eq!(
            unlisted.url,
            "https://forge.example.test/forge/forge-owner/unlisted.git"
        );

        cfg.forge = None;
        let legacy = shell_checkout(
            &cfg,
            author,
            "20261213-040000-000003".into(),
            "demo".into(),
            head,
            &args,
        );
        assert_eq!(legacy.url, cfg.github.clone_url_for("demo"));
    }
}
