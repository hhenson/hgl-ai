use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::build::{
    BUILD_VERSION, BuildStatus, NotRunCause, Platform, StepStatus, StepSummary, Summary, Tests,
};
use crate::config::{AfterFailure, DEFAULT_AFTER_FAILURE_MINUTES};
use crate::exec::{Cancel, Executor, HostError, Workspace};
use crate::recipe::{Recipe, Step, StepTrigger};
use crate::selection;
use crate::utc_now_stamp;
pub mod admission;
pub use admission::{BuildAdmission, SliceRegistration};
mod capacity;
mod failed;
pub(crate) mod figures;
pub(crate) mod fixed;
pub(crate) mod memory;
pub(crate) mod peaks;
mod refused;
mod resident;
mod schedule;
mod step;
pub(crate) mod test_retry;
pub(crate) mod times;
pub(crate) use refused::{NoPlan, check_names};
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

/// Policy for steps after another step fails for good (hgl-ai#5711).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailurePolicy {
    pub mode: AfterFailure,
    pub minutes: u32,
}

impl Default for FailurePolicy {
    fn default() -> Self {
        Self {
            mode: AfterFailure::FinishRunning,
            minutes: DEFAULT_AFTER_FAILURE_MINUTES,
        }
    }
}

impl FailurePolicy {
    /// Whether a waiting step with `usual_ms` may start after an earlier failure.
    pub fn allows(self, usual_ms: Option<u64>) -> bool {
        match self.mode {
            AfterFailure::GoOn => true,
            AfterFailure::Stop => false,
            AfterFailure::FinishRunning => {
                self.minutes > 0
                    && usual_ms.is_some_and(|ms| ms <= u64::from(self.minutes) * 60_000)
            }
        }
    }
}

/// Source of the active [`FailurePolicy`] for a run.
#[derive(Clone)]
pub struct FailureSource(Arc<dyn Fn() -> FailurePolicy + Send + Sync>);

impl FailureSource {
    pub fn fixed(mode: AfterFailure, minutes: u32) -> Self {
        let policy = FailurePolicy { mode, minutes };
        Self(Arc::new(move || policy))
    }

    pub fn live(read: impl Fn() -> FailurePolicy + Send + Sync + 'static) -> Self {
        Self(Arc::new(read))
    }

    pub fn get(&self) -> FailurePolicy {
        (self.0)()
    }
}

impl std::fmt::Debug for FailureSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FailureSource").field(&self.get()).finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub(crate) resume: Option<crate::plan::resume::Resume>,
    /// A finding runs each selected step once. Map internal step names
    /// to requested binaries or to identifiers in an opted-in runner.
    pub(crate) program_ids: Option<BTreeMap<String, Vec<String>>>,
    #[cfg(unix)]
    pub(crate) reuse: Option<crate::lane::reuse::Store>,
    pub(crate) resources: BTreeMap<String, crate::exec::Resource>,
    pub release: bool,
    pub times: u32,
    /// Resource policy supplied by a native builder lane.
    pub admission: Option<BuildAdmission>,
    /// The same host limit that the serial lane used when reading the recipe.
    pub serial_processors: Option<usize>,
    /// The runs whose measured peaks count for the steps of this one ([`peaks::scope`]).
    pub measured_as: String,
    /// Only these steps.
    pub only: Option<Vec<String>>,
    /// The build's own plan of these steps, in place of the run's scope.
    pub plan: Option<Vec<selection::PlanRow>>,
    /// The handoff's plan of every step of the recipe, for a run of a fixed main.
    pub(crate) main: Option<Vec<fixed::Row>>,
    /// Keep an explicit omission visible in the plan and in the receipt.
    pub without: Option<String>,
    pub keep_going: bool,
    pub trigger: Trigger,
    pub gate: bool,
    pub ready: bool,
    /// The tests of a gate can select the train trigger.
    pub train: bool,
    /// What to do after a step fails for good (hgl-ai#5711). `None` leaves legacy
    /// `keep_going` / `gate` rules in charge.
    pub after_failure: Option<FailureSource>,
    /// Usual duration of each step in ms, from prior passes on this host.
    pub step_usual_ms: BTreeMap<String, u64>,
    /// Shared step-duration table updated as passing single-execution steps complete.
    pub(crate) step_times: Option<Arc<std::sync::Mutex<times::StepTimes>>>,
    /// Scope key under which this run records completed passing step durations.
    pub time_scope: String,
    /// Environment of every step, before the recipe's (the caller's build variables).
    pub env: Vec<(String, String)>,
    /// What the files that each step leaves may take.
    pub artifact_limit: crate::exec::ArtifactLimit,
    /// The run, for the command that shows a whole log.
    pub run: String,
    /// What a failed step shows of its output.
    pub failed: crate::config::Failed,
    /// Where the step logs and artifacts go (a local directory).
    pub log_dir: PathBuf,
}

impl Options {
    pub(crate) fn runs_after_failure(&self, step: &str, policy: FailurePolicy) -> bool {
        policy.allows(self.step_usual_ms.get(step).copied())
    }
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
        waiting_jobs: Default::default(),
        held_jobs: Default::default(),
        admission: None,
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
/// Why no run on this host has the step.
fn elsewhere(step: &Step, platform: Platform) -> Option<&'static str> {
    if !step.applies(platform) {
        return Some("does not run on this platform");
    }
    (!step.on_arch(Some(std::env::consts::ARCH))).then_some("does not run on this processor")
}
/// Why the run's scope leaves out a step, whoever named it.
fn scope_exclusion(step: &Step, platform: Platform, opts: &Options) -> Option<&'static str> {
    if let Some(why) = elsewhere(step, platform) {
        return Some(why);
    }
    let selected = match (opts.release, &opts.trigger) {
        // The night adds to a release: a step without `on` is no night's test.
        (true, Trigger::Nightly) => {
            step.on.is_some() && step.trigger_skip(&Trigger::Nightly).is_none()
        }
        // Whole release tests include train-only steps at gate.
        (true, _) => step.on.as_deref().is_none_or(|on| {
            on.iter().any(|t| match t {
                StepTrigger::Nightly => false,
                StepTrigger::Train => opts.train,
                _ => true,
            })
        }),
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

pub(crate) struct Plan<'a> {
    pub(crate) rows: Vec<(&'a Step, selection::StepPlan)>,
    absent: std::collections::HashMap<&'a str, String>,
}

/// Resource preparation and scheduling must agree on every runnable row.
pub(crate) fn plan<'a>(
    recipe: &'a Recipe,
    platform: Platform,
    opts: &Options,
) -> Result<Plan<'a>, NoPlan> {
    if let Some(rows) = &opts.main {
        return fixed::plan(recipe, platform, rows);
    }
    check_names(recipe, platform, opts)?;
    let steps = recipe
        .plan(platform, opts.only.as_deref())
        .map_err(|e| e.to_string())?;
    // A plan has a row for each step of this host, so it alone decides there.
    let by_plan = match &opts.plan {
        None => None,
        Some(rows) => {
            let mut here = steps.clone();
            here.retain(|step| elsewhere(step, platform).is_none());
            Some(selection::by_step(
                rows,
                &here,
                opts.ready,
                opts.train,
                recipe.release.is_some(),
            )?)
        }
    };
    let row = |step: &Step| by_plan.as_ref().and_then(|p| p.get(&step.name)).copied();
    let ready_omission = |step: &Step| {
        by_plan.is_none()
            && opts.release
            && opts.ready
            && opts.only.is_none()
            && opts.trigger != Trigger::Nightly
            && elsewhere(step, platform).is_none()
            && step.waits_for_train()
    };
    let left_out = |step: &Step| match row(step) {
        Some(plan) => plan
            .is_skipped()
            .then_some("the build's test plan leaves out"),
        None if ready_omission(step) => Some("this run leaves for the train"),
        None => scope_exclusion(step, platform, opts),
    };
    let named = opts.only.is_some();
    // Whoever names a step is shown what became of it, so the plan keeps one
    // that its trigger leaves out.
    let mut planned: Vec<_> = steps
        .into_iter()
        .filter(|step| {
            named || row(step).is_some() || ready_omission(step) || left_out(step).is_none()
        })
        .map(|step| {
            let left_for = ready_omission(step).then_some(crate::build::LeftFor::Train);
            let plan = row(step).unwrap_or_else(|| selection::StepPlan {
                left_for,
                omitted: opts.without.as_ref() == Some(&step.name),
                trigger_skip: if left_for.is_some() {
                    Some(crate::build::TriggerSkip::TriggerMismatch)
                } else {
                    left_out(step).and_then(|_| step.trigger_skip(&opts.trigger))
                },
                ..Default::default()
            });
            (step, plan)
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
    // A build's plan can leave out every step, and its run passes.
    let none = match by_plan {
        Some(_) => false,
        None => planned
            .iter()
            .all(|(_, plan)| plan.trigger_skip.is_some() && plan.left_for.is_none()),
    };
    if none {
        return Err("no matching test plan for this platform".to_owned().into());
    }
    if let Some(prior) = &opts.resume
        && (prior.rows.len() != planned.len()
            || planned.iter().any(|(step, how)| {
                !prior.rows.contains_key(&step.name)
                    || (how.is_skipped() && prior.passed(&step.name))
            }))
    {
        return Err("retry steps differ from the original plan"
            .to_owned()
            .into());
    }
    if let Some(prior) = &opts.resume {
        prior.plan(&mut planned, &absent);
    }
    Ok(Plan {
        rows: planned,
        absent,
    })
}

pub(crate) fn skipped_step(
    index: usize,
    name: &str,
    plan: selection::StepPlan,
    opts: &Options,
) -> StepSummary {
    let mut step = StepSummary::new(name, StepStatus::Skipped);
    step.index = u32::try_from(index + 1).ok();
    step.selection = plan.selection;
    step.trigger_skip = plan.trigger_skip;
    step.left_for = plan.left_for;
    if let Some(rows) = &opts.main {
        let row = rows.iter().find(|row| row.name == name);
        step.reason = row.and_then(|row| row.reason.clone());
    }
    if plan.omitted {
        step.reason = Some(
            if opts.without.as_deref() == Some(name) {
                "left out by the override (without)"
            } else {
                "left out by the landed recipe"
            }
            .into(),
        );
    }
    step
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
    let mut serial;
    let mut recipe = recipe;
    let checked = match &opts.admission {
        Some(policy) => policy.host.check_jobs(recipe, exec.platform()),
        None if opts.serial_processors.is_some() || exec.kind() == "local" => {
            serial = recipe.clone();
            let result = figures::Rules::of(0).set_jobs(
                &mut serial,
                exec.platform(),
                std::env::consts::ARCH,
                opts.serial_processors.unwrap_or_else(|| {
                    std::thread::available_parallelism().map_or(usize::MAX, usize::from)
                }),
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
    let failed = |s, why: String| Driven {
        summary: not_run(s, why),
        unreachable: false,
    };
    if let Err(e) = std::fs::create_dir_all(log_dir) {
        return failed(s, e.to_string());
    }
    let Plan {
        rows: planned,
        absent,
    } = match plan(recipe, exec.platform(), opts) {
        Ok(plan) => plan,
        Err(refused) => {
            s.not_run_cause = refused.invalid.then_some(NotRunCause::InvalidRequest);
            return failed(s, refused.why);
        }
    };
    if planned.is_empty() {
        s.total_steps = Some(0);
        s.status = BuildStatus::Pass;
        if cancel.is_cancelled() {
            s = cancelled(s, "ended");
        }
        s.ended_at = Some(utc_now_stamp());
        return Driven {
            summary: s,
            unreachable: false,
        };
    }
    let indices: Vec<_> = planned
        .iter()
        .enumerate()
        .filter(|(_, (_, p))| !p.is_skipped() && !p.carried)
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
    // Only scheduled attempts have a plan size. Scratch failure leaves the prior proof intact.
    s.total_steps = Some(planned.len() as u32);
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
pub(crate) mod scripted;

#[cfg(test)]
fn compiler_recipe() -> Recipe {
    Recipe::parse(include_str!("../tests/fixtures/recipes/hgl-compiler.toml")).unwrap()
}
