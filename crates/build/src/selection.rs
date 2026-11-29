use std::collections::BTreeSet;

use hgl_ai_proto::build::StepSelection as Selection;
use hgl_ai_proto::check_head;

use crate::exec::{Executor, Workspace};
use crate::recipe::{Need, Step};

/// What started the build. Only a pull request with a usable base can omit steps.
#[derive(Debug, Clone, Default)]
pub enum Trigger {
    #[default]
    Full,
    PullRequest {
        base: Option<String>,
    },
    ReleaseTag,
    WorkflowDispatch,
    Nightly,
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

pub(crate) fn plan<'a>(
    exec: &dyn Executor,
    ws: &Workspace,
    steps: Vec<&'a Step>,
    trigger: &Trigger,
) -> Vec<(&'a Step, Option<Selection>)> {
    if steps.iter().all(|s| s.paths.is_none()) {
        return steps.into_iter().map(|step| (step, None)).collect();
    }
    let comparison = match trigger {
        Trigger::PullRequest { base: Some(base) } => {
            comparison_head(exec, ws, base).map(|head| (base.as_str(), head))
        }
        _ => None,
    };
    let comparison = comparison
        .as_ref()
        .map(|(base, head)| (*base, head.as_str()));

    // A selected step can require any earlier step in the plan, including one
    // that would otherwise be omitted by its own path filter.
    let mut needed = BTreeSet::new();
    let mut plan = Vec::with_capacity(steps.len());
    for step in steps.into_iter().rev() {
        let mut selected = step.paths.as_ref().map(|paths| match trigger {
            Trigger::PullRequest { .. } => compare(exec, ws, comparison, paths),
            Trigger::Full => Selection::Full,
            Trigger::ReleaseTag => Selection::ReleaseTag,
            Trigger::WorkflowDispatch => Selection::WorkflowDispatch,
            Trigger::Nightly => Selection::Nightly,
        });
        if selected == Some(Selection::Unrelated) && needed.contains(&step.name) {
            selected = Some(Selection::Required);
        }
        if selected != Some(Selection::Unrelated) {
            needed.extend(step.needs().into_iter().filter_map(|need| match need {
                Need::Step(dep) => Some(dep),
                _ => None,
            }));
        }
        plan.push((step, selected));
    }
    plan.reverse();
    plan
}
