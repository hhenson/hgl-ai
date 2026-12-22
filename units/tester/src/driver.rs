use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::build::{BUILD_VERSION, BuildStatus, Platform, Summary, Tests};
use crate::exec::{Cancel, Executor, HostError, Workspace};
use crate::recipe::{Recipe, Step, StepTrigger};
use crate::selection;
use crate::utc_now_stamp;
pub mod admission;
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
    pub slot: Option<crate::build::SlotUse>,
    /// A worktree build (hgl-ai#1321): a snapshot of a role's worktree, no verdict.
    pub worktree: bool,
    pub reoffered_from: Option<String>,
    /// The job's wait before it started, in milliseconds (hgl-ai#1321).
    pub queued_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub release: bool,
    pub times: u32,
    /// Resource policy supplied by a native builder lane.
    pub admission: Option<BuildAdmission>,
    /// Only these steps.
    pub only: Option<Vec<String>>,
    /// Keep an explicit omission visible in the plan and in the receipt.
    pub without: Option<String>,
    pub keep_going: bool,
    pub trigger: Trigger,
    pub gate: bool,
    /// Environment of every step, before the recipe's (the caller's build variables).
    pub env: Vec<(String, String)>,
    /// Where the step logs and artifacts go (a local directory).
    pub log_dir: PathBuf,
}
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

pub use crate::client::summary::{cancelled, not_run};
/// How [`drive`] ended.
pub struct Driven {
    pub summary: Summary,
    /// The executor lost contact or supervision. The partial build is to be
    /// retried, not reported as failed.
    pub unreachable: bool,
}
/// Why the run's scope leaves out a step, whoever named it.
fn scope_exclusion(step: &Step, platform: Platform, opts: &Options) -> Option<&'static str> {
    if !step.applies(platform) {
        return Some("does not run on this platform");
    }
    if !step.on_arch(Some(std::env::consts::ARCH)) {
        return Some("does not run on this processor");
    }
    let selected = match (opts.release, &opts.trigger) {
        // The night adds to a release: a step without `on` is no night's test.
        (true, Trigger::Nightly) => {
            step.on.is_some() && step.trigger_skip(&Trigger::Nightly).is_none()
        }
        // A release runs the recipe whole, but for what runs only at night.
        (true, _) => step
            .on
            .as_deref()
            .is_none_or(|on| on.iter().any(|t| *t != StepTrigger::Nightly)),
        (false, Trigger::Manual) => true,
        (false, trigger) => step.trigger_skip(trigger).is_none(),
    };
    (!selected).then_some("this run's trigger does not select")
}
/// Whether the night's run of `recipe` has any test on this host.
pub fn has_night_tests(recipe: &Recipe, platform: Platform) -> bool {
    let night = Options {
        release: true,
        trigger: Trigger::Nightly,
        ..Default::default()
    };
    let mut steps = recipe.steps.iter();
    steps.any(|step| scope_exclusion(step, platform, &night).is_none())
}
fn read_log(p: &Path) -> Vec<u8> {
    use std::io::Read;
    let mut b = Vec::new();
    if let Ok(f) = std::fs::File::open(p) {
        let _ = f.take(PARSE_LIMIT).read_to_end(&mut b);
    }
    b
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
    let failed = |s, why: String| Driven {
        summary: not_run(s, why),
        unreachable: false,
    };
    if let Err(e) = std::fs::create_dir_all(log_dir) {
        return failed(s, e.to_string());
    }
    let steps = match recipe.plan(exec.platform(), opts.only.as_deref()) {
        Ok(steps) => steps,
        Err(e) => return failed(s, e.to_string()),
    };
    let platform = exec.platform();
    let left_out = |step: &Step| scope_exclusion(step, platform, opts);
    let named = opts.only.is_some();
    // Whoever names a step is shown what became of it, so the plan keeps one
    // that its trigger leaves out. A processor is refused, as a platform is.
    if let Some(step) = steps
        .iter()
        .find(|s| named && !s.on_arch(Some(std::env::consts::ARCH)))
    {
        let why = format!(
            "step {:?} does not run on {}",
            step.name,
            std::env::consts::ARCH
        );
        return failed(s, why);
    }
    let planned: Vec<_> = steps
        .into_iter()
        .filter(|step| named || left_out(step).is_none())
        .map(|step| {
            (
                step,
                selection::StepPlan {
                    omitted: opts.without.as_ref() == Some(&step.name),
                    trigger_skip: left_out(step).and_then(|_| step.trigger_skip(&opts.trigger)),
                    ..Default::default()
                },
            )
        })
        .collect();
    // A named plan drops a prerequisite by not naming it, and an omission
    // bypasses it. One that the scope removed is still required.
    let absent = recipe
        .steps
        .iter()
        .filter(|step| {
            opts.without.as_ref() != Some(&step.name)
                && opts.only.as_ref().is_none_or(|o| o.contains(&step.name))
        })
        .filter_map(|step| {
            let why = left_out(step)?;
            Some((
                step.name.as_str(),
                format!("needs step {}, which {why}", step.name),
            ))
        })
        .collect();
    if planned.iter().all(|(_, plan)| plan.trigger_skip.is_some())
        || opts.only.as_ref().is_some_and(|o| o.len() != planned.len())
    {
        return failed(s, "no matching test plan for this platform".into());
    }
    s.total_steps = Some(planned.len() as u32);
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
    let context = StepContext {
        started,
        exec,
        ws,
        build_stop: cancel,
        recipe,
        opts,
        build_env: opts.env.clone(),
        scratch_root,
    };
    schedule::run(&context, planned, absent, s, cancel, progress, WIDTH)
}
#[cfg(test)]
mod scripted;

#[cfg(test)]
fn compiler_recipe() -> Recipe {
    Recipe::parse(include_str!("../tests/fixtures/recipes/hgl-compiler.toml")).unwrap()
}
