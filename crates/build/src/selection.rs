use std::collections::BTreeSet;

use hgl_ai_proto::build::{StepSelection as Selection, TriggerSkip};
use hgl_ai_proto::check_head;

use crate::exec::{Executor, Workspace};
use crate::recipe::{Need, Step, StepTrigger};

/// What started the build.
#[derive(Debug, Clone, Default)]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StepPlan {
    pub selection: Option<Selection>,
    pub trigger_skip: Option<TriggerSkip>,
}

impl StepPlan {
    pub(crate) fn is_skipped(self) -> bool {
        self.trigger_skip.is_some() || self.selection == Some(Selection::Unrelated)
    }
}

fn trigger_matches(on: &[StepTrigger], trigger: &Trigger) -> bool {
    on.iter().any(|t| {
        matches!(
            (t, trigger),
            (StepTrigger::Main, Trigger::Full)
                | (StepTrigger::Release, Trigger::ReleaseTag)
                | (StepTrigger::PullRequest, Trigger::PullRequest { .. })
                | (StepTrigger::WorkflowDispatch, Trigger::WorkflowDispatch)
                | (StepTrigger::Nightly, Trigger::Nightly)
        )
    })
}

fn trigger_skip_reason(on: &[StepTrigger]) -> TriggerSkip {
    let has_main = on.contains(&StepTrigger::Main);
    let has_release = on.contains(&StepTrigger::Release);
    let only_main_release = on
        .iter()
        .all(|t| matches!(t, StepTrigger::Main | StepTrigger::Release));
    if only_main_release {
        match (has_main, has_release) {
            (true, true) => TriggerSkip::MainReleaseOnly,
            (true, false) => TriggerSkip::MainOnly,
            (false, true) => TriggerSkip::ReleaseOnly,
            (false, false) => TriggerSkip::TriggerMismatch,
        }
    } else {
        TriggerSkip::TriggerMismatch
    }
}

/// Compare the prepared checkout with its exact base. Resolve HEAD once so all
/// filters use the same commit. A missing base or a checkout off that base runs fully.
fn comparison_head(exec: &dyn Executor, ws: &Workspace, base: &str) -> Option<String> {
    check_head(base).ok()?;
    let out = exec
        .git(
            &ws.src,
            &[
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                "HEAD^{commit}",
            ],
        )
        .ok()?;
    let head = out.stdout.trim();
    check_head(head).ok()?;
    if !out.ok || !out.stderr.is_empty() {
        return None;
    }
    let ancestry = exec
        .git(
            &ws.src,
            &[
                "--no-replace-objects",
                "merge-base",
                "--is-ancestor",
                base,
                head,
            ],
        )
        .ok()?;
    (ancestry.ok && ancestry.stderr.is_empty()).then(|| head.to_owned())
}

fn compare(
    exec: &dyn Executor,
    ws: &Workspace,
    comparison: Option<(&str, &str)>,
    paths: &[String],
) -> Selection {
    let Some((base, head)) = comparison else {
        return Selection::Unavailable;
    };
    // Git handles non-UTF-8 names, deletions and both sides of moves. Quiet diff
    // supplies only a status, so no paths or Git diagnostics enter the summary.
    let specs: Vec<_> = paths.iter().map(|p| format!(":(top,glob){p}")).collect();
    let mut args = vec![
        "--no-replace-objects",
        "--no-literal-pathspecs",
        "diff",
        "--quiet",
        "--no-ext-diff",
        "--no-renames",
        "--no-relative",
        "--ignore-submodules=none",
        base,
        head,
        "--",
    ];
    args.extend(specs.iter().map(String::as_str));
    match exec.git(&ws.src, &args) {
        Ok(out) if out.stderr.is_empty() => match out.code {
            Some(0) => Selection::Unrelated,
            Some(1) => Selection::Matched,
            _ => Selection::Unavailable,
        },
        _ => Selection::Unavailable,
    }
}

/// The trigger a builder gives a remote job (hgl-ai#1385): a pull request (`verdict`,
/// `issue > 0` or `base`) or `main`. Only a gate build that is not a full verdict filters
/// its steps by path; `base` is the prepared checkout's base commit.
pub(crate) fn job_trigger(job: &hgl_ai_proto::build::BuildJob, base: Option<String>) -> Trigger {
    if job.verdict.is_some() || job.issue > 0 || job.base.is_some() {
        Trigger::PullRequest {
            base,
            full: job.verdict.is_none() || job.full,
        }
    } else {
        Trigger::Full
    }
}

pub(crate) fn plan<'a>(
    exec: &dyn Executor,
    ws: &Workspace,
    steps: Vec<&'a Step>,
    trigger: &Trigger,
) -> Vec<(&'a Step, StepPlan)> {
    if steps.iter().all(|s| s.paths.is_none() && s.on.is_none()) {
        return steps
            .into_iter()
            .map(|step| (step, StepPlan::default()))
            .collect();
    }
    let comparison = match trigger {
        Trigger::PullRequest {
            base: Some(base),
            full: false,
        } => comparison_head(exec, ws, base).map(|head| (base.as_str(), head)),
        _ => None,
    };
    let comparison = comparison
        .as_ref()
        .map(|(base, head)| (*base, head.as_str()));
    plan_by(steps, trigger, |paths| compare(exec, ws, comparison, paths))
}

/// [`plan`] with the path comparison of a pull request's step given: `compare` answers
/// for a step's `paths` filter. Submission plans with every filter unrelated and with
/// every one matched to bound the steps that may run (hgl-ai#1690).
pub(crate) fn plan_by<'a>(
    steps: Vec<&'a Step>,
    trigger: &Trigger,
    mut compare: impl FnMut(&[String]) -> Selection,
) -> Vec<(&'a Step, StepPlan)> {
    // A selected step can require any earlier step in the plan, including one
    // that would otherwise be omitted by its own path filter. Trigger exclusions
    // (`on`) are never bypassed by downstream dependencies.
    let mut needed = BTreeSet::new();
    let mut plan = Vec::with_capacity(steps.len());
    for step in steps.into_iter().rev() {
        let mut planned = if let Some(on) = &step.on
            && !trigger_matches(on, trigger)
        {
            StepPlan {
                selection: None,
                trigger_skip: Some(trigger_skip_reason(on)),
            }
        } else {
            let selection = step.paths.as_ref().map(|paths| match trigger {
                Trigger::PullRequest { full: false, .. } => compare(paths),
                Trigger::Full | Trigger::PullRequest { full: true, .. } => Selection::Full,
                Trigger::ReleaseTag => Selection::ReleaseTag,
                Trigger::WorkflowDispatch => Selection::WorkflowDispatch,
                Trigger::Nightly => Selection::Nightly,
            });
            StepPlan {
                selection,
                trigger_skip: None,
            }
        };
        if planned.selection == Some(Selection::Unrelated) && needed.contains(&step.name) {
            planned.selection = Some(Selection::Required);
        }
        if !planned.is_skipped() {
            needed.extend(step.needs().into_iter().filter_map(|need| match need {
                Need::Step(dep) => Some(dep),
                _ => None,
            }));
        }
        plan.push((step, planned));
    }
    plan.reverse();
    plan
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use hgl_ai_proto::build::Platform;

    use super::*;
    use crate::exec::{
        Cancel, CargoPaths, Checkout, HostError, Out, Prep, Probe, StepRun, StepSpec,
    };
    use crate::recipe::Recipe;

    struct FakeExec {
        diff_changed: bool,
    }

    impl Executor for FakeExec {
        fn platform(&self) -> Platform {
            Platform::Linux
        }
        fn kind(&self) -> &'static str {
            "fake"
        }
        fn sdk_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn sdk(&self, _: &str) -> Option<String> {
            None
        }
        fn has_tool(&self, _: &str) -> Result<bool, HostError> {
            Ok(true)
        }
        fn prepare(&self, _: &Checkout) -> Result<Workspace, Prep> {
            unreachable!()
        }
        fn fetch_dependencies(
            &self,
            _: &Workspace,
            _: Option<&CargoPaths>,
            _: &[crate::recipe::Source],
            _: &Path,
            _: &Cancel,
        ) -> Result<Vec<(String, String)>, String> {
            Ok(Vec::new())
        }
        fn run_step(&self, _: &Workspace, _: &StepSpec, _: &Path, _: &Cancel) -> StepRun {
            unreachable!()
        }
        fn collect(
            &self,
            _: &Workspace,
            _: &str,
            _: &[String],
            _: &[(String, String)],
            _: &Path,
            _: &Cancel,
        ) -> Vec<std::path::PathBuf> {
            Vec::new()
        }
        fn git(&self, _: &str, args: &[&str]) -> Result<Out, HostError> {
            if args.contains(&"rev-parse") {
                return Ok(Out {
                    ok: true,
                    code: Some(0),
                    stdout: format!("{}\n", "b".repeat(40)),
                    stderr: String::new(),
                });
            }
            if args.contains(&"merge-base") {
                return Ok(Out {
                    ok: true,
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if args.contains(&"diff") {
                return Ok(Out {
                    ok: !self.diff_changed,
                    code: Some(i32::from(self.diff_changed)),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            unreachable!("unexpected git args: {args:?}")
        }
        fn cleanup(&self, _: &Workspace) -> Result<(), HostError> {
            Ok(())
        }
        fn clean_all(&self, _: &BTreeSet<String>) -> Result<(), HostError> {
            Ok(())
        }
        fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
            Ok(Vec::new())
        }
        fn cargo_cache_path(&self, slot: &str) -> String {
            slot.to_string()
        }
        fn cargo_cache_size(&self, _: &str) -> Result<u64, HostError> {
            Ok(0)
        }
        fn remove_cargo_cache(&self, _: &str) -> Result<(), HostError> {
            Ok(())
        }
        fn probe(&self, _: &[String]) -> Result<Probe, HostError> {
            unreachable!()
        }
        fn shell(&self, _: &Workspace, _: &[(String, String)]) -> std::io::Result<i32> {
            unreachable!()
        }
    }

    fn ws() -> Workspace {
        Workspace {
            src: ".".into(),
            build: ".".into(),
            tmp: ".".into(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        }
    }

    #[test]
    fn step_on_selector_filters_by_trigger_even_on_full_pr_and_matched_paths() {
        let recipe = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "prep"
run = "true"
paths = ["other/**"]
[[step]]
name = "musl"
run = "true"
on = ["main", "release"]
paths = ["crates/**"]
needs = ["step:prep"]
[[step]]
name = "main-only"
run = "true"
on = ["main"]
[[step]]
name = "release-only"
run = "true"
on = ["release"]
[[step]]
name = "unit"
run = "true"
paths = ["crates/**"]
"#,
        )
        .unwrap();
        let steps = recipe.plan(Platform::Linux, None).unwrap();
        let base = "a".repeat(40);
        let exec = FakeExec { diff_changed: true };

        let skip = |reason| StepPlan {
            selection: None,
            trigger_skip: Some(reason),
        };
        let sel = |selection| StepPlan {
            selection: Some(selection),
            trigger_skip: None,
        };

        // PR gate build (paths match crates/**): musl, main-only, release-only are skipped by trigger.
        let pr = plan(
            &exec,
            &ws(),
            steps.clone(),
            &Trigger::PullRequest {
                base: Some(base.clone()),
                full: false,
            },
        );
        assert_eq!(pr[0].1, sel(Selection::Matched));
        assert_eq!(pr[1].1, skip(TriggerSkip::MainReleaseOnly));
        assert_eq!(pr[2].1, skip(TriggerSkip::MainOnly));
        assert_eq!(pr[3].1, skip(TriggerSkip::ReleaseOnly));
        assert_eq!(pr[4].1, sel(Selection::Matched));

        // Full PR gate build: still skips main/release-only steps, while unit gets Full.
        let full_pr = plan(
            &exec,
            &ws(),
            steps.clone(),
            &Trigger::PullRequest {
                base: Some(base),
                full: true,
            },
        );
        assert_eq!(full_pr[1].1, skip(TriggerSkip::MainReleaseOnly));
        assert_eq!(full_pr[2].1, skip(TriggerSkip::MainOnly));
        assert_eq!(full_pr[3].1, skip(TriggerSkip::ReleaseOnly));
        assert_eq!(full_pr[4].1, sel(Selection::Full));

        // Main build (Trigger::Full): musl and main-only run; release-only is skipped.
        let main = plan(&exec, &ws(), steps.clone(), &Trigger::Full);
        assert_eq!(main[1].1, sel(Selection::Full));
        assert_eq!(main[2].1, StepPlan::default());
        assert_eq!(main[3].1, skip(TriggerSkip::ReleaseOnly));
        assert_eq!(main[4].1, sel(Selection::Full));

        // Release build: musl and release-only run; main-only is skipped.
        let rel = plan(&exec, &ws(), steps, &Trigger::ReleaseTag);
        assert_eq!(rel[1].1, sel(Selection::ReleaseTag));
        assert_eq!(rel[2].1, skip(TriggerSkip::MainOnly));
        assert_eq!(rel[3].1, StepPlan::default());
        assert_eq!(rel[4].1, sel(Selection::ReleaseTag));
    }

    #[test]
    fn trigger_skipped_step_does_not_pull_in_its_own_step_dependencies() {
        let recipe = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "prep"
run = "true"
paths = ["tools/**"]
[[step]]
name = "musl"
run = "true"
on = ["main", "release"]
needs = ["step:prep"]
[[step]]
name = "downstream"
run = "true"
needs = ["step:musl"]
"#,
        )
        .unwrap();
        let steps = recipe.plan(Platform::Linux, None).unwrap();
        let planned = plan(
            &FakeExec {
                diff_changed: false,
            },
            &ws(),
            steps,
            &Trigger::PullRequest {
                base: Some("a".repeat(40)),
                full: false,
            },
        );
        // `musl` stays trigger-skipped even though `downstream` needs it, and `prep` stays
        // `Unrelated` because `musl` was skipped by trigger.
        assert_eq!(
            planned[0].1,
            StepPlan {
                selection: Some(Selection::Unrelated),
                trigger_skip: None
            }
        );
        assert_eq!(
            planned[1].1,
            StepPlan {
                selection: None,
                trigger_skip: Some(TriggerSkip::MainReleaseOnly)
            }
        );
        assert_eq!(planned[2].1, StepPlan::default());
    }
}
