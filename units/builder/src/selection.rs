use crate::build::StepSelection as Selection;
use crate::check_head;

use crate::exec::{Executor, Workspace};
use crate::recipe::{Step, unnamed_pathspecs};

pub use crate::client::selection::{Purpose, StepPlan, Trigger, plan_by, plan_for};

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

pub(crate) fn compare(
    exec: &dyn Executor,
    src: &str,
    comparison: Option<(&str, &str)>,
    paths: &[String],
) -> Selection {
    let specs: Vec<_> = paths.iter().map(|p| format!(":(top,glob){p}")).collect();
    match diff_status(exec, src, comparison, &specs) {
        Some(true) => Selection::Matched,
        Some(false) => Selection::Unrelated,
        None => Selection::Unavailable,
    }
}

/// Whether a changed path is named by no step's `paths` and no `inert` pattern
/// (hgl-ai#1742). `None`: the comparison is unavailable.
fn unnamed_change(
    exec: &dyn Executor,
    ws: &Workspace,
    comparison: Option<(&str, &str)>,
    named: &[String],
) -> Option<bool> {
    diff_status(exec, &ws.src, comparison, &unnamed_pathspecs(named))
}

/// Whether the change between the base and the head touches `specs`; `None` when it
/// cannot be told.
fn diff_status(
    exec: &dyn Executor,
    src: &str,
    comparison: Option<(&str, &str)>,
    specs: &[String],
) -> Option<bool> {
    let (base, head) = comparison?;
    // Git handles non-UTF-8 names, deletions and both sides of moves. Quiet diff
    // supplies only a status, so no paths or Git diagnostics enter the summary.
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
    match exec.git(src, &args) {
        Ok(out) if out.stderr.is_empty() => match out.code {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// The step environment key by which a recipe step asks for its changed paths
/// (hgl-ai#1698). An existing recipe field, so builders without this support still
/// parse the recipe and run the step in full.
pub const SELECT_ENV: &str = "HGL_AI_TEST_SELECT";
/// The only [`SELECT_ENV`] value understood.
pub const SELECT_CHANGED: &str = "changed-paths";
/// The changed paths an iteration step may choose its tests from: those under its own
/// path filter, repository-relative, separated by single spaces.
pub const CHANGED_ENV: &str = "HGL_AI_CHANGED_PATHS";
/// Every changed path, in the same form: a shared input outside the step's filter (a
/// toolchain file, say) still widens its choice to the full suite.
pub const CHANGED_ALL_ENV: &str = "HGL_AI_CHANGED_ALL";

/// The changed paths an asking step gets (hgl-ai#1698).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Offer {
    /// How many paths are under the step's filter.
    pub count: u32,
    /// The paths under the step's filter.
    pub under: String,
    /// Every changed path.
    pub all: String,
}
const CHANGED_MAX: usize = 2_000;
const CHANGED_MAX_BYTES: usize = 64 * 1024;

/// The changed paths given to each selected step that asks for them, by plan index.
///
/// Only an iteration build gets them: the caller never asks on a gate build, so a gate
/// step always runs its whole suite. A step gets them only when its own path filter
/// matched against the exact base (BUILD-15); a step run for any other reason (full,
/// required, unavailable comparison) runs in full. It gets every changed path too, so a
/// shared input its filter leaves out still widens the choice. A path list that is too
/// long or holds a name outside `[A-Za-z0-9._/@+-]` is not given, so the step runs in
/// full.
pub(crate) fn changed_paths(
    exec: &dyn Executor,
    ws: &Workspace,
    planned: &[(&Step, StepPlan)],
    trigger: &Trigger,
) -> std::collections::BTreeMap<usize, Offer> {
    let mut offered = std::collections::BTreeMap::new();
    let Trigger::PullRequest {
        base: Some(base),
        full: false,
    } = trigger
    else {
        return offered;
    };
    let asks = |step: &Step, plan: &StepPlan| {
        plan.selection == Some(Selection::Matched)
            && step.env.get(SELECT_ENV).map(String::as_str) == Some(SELECT_CHANGED)
            && step.paths.is_some()
    };
    if !planned.iter().any(|(step, plan)| asks(step, plan)) {
        return offered;
    }
    let Some(head) = comparison_head(exec, ws, base) else {
        return offered;
    };
    let Some((_, all)) = names(exec, ws, base, &head, &[]) else {
        return offered;
    };
    for (index, (step, plan)) in planned.iter().enumerate() {
        if !asks(step, plan) {
            continue;
        }
        let paths = step.paths.as_deref().unwrap_or_default();
        if let Some((count, under)) = names(exec, ws, base, &head, paths) {
            offered.insert(
                index,
                Offer {
                    count,
                    under,
                    all: all.clone(),
                },
            );
        }
    }
    offered
}

fn names(
    exec: &dyn Executor,
    ws: &Workspace,
    base: &str,
    head: &str,
    paths: &[String],
) -> Option<(u32, String)> {
    // No filter: every changed path.
    let specs: Vec<_> = paths.iter().map(|p| format!(":(top,glob){p}")).collect();
    let mut args = vec![
        "--no-replace-objects",
        "--no-literal-pathspecs",
        "diff",
        "--name-only",
        "-z",
        "--no-ext-diff",
        "--no-renames",
        "--no-relative",
        "--ignore-submodules=none",
        base,
        head,
        "--",
    ];
    args.extend(specs.iter().map(String::as_str));
    let out = exec.git(&ws.src, &args).ok()?;
    if !out.ok || out.code != Some(0) || !out.stderr.is_empty() {
        return None;
    }
    changed_list(&out.stdout)
}

/// Check and join NUL-separated `git diff --name-only -z` output.
fn changed_list(stdout: &str) -> Option<(u32, String)> {
    let safe = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._/@+-".contains(&b))
    };
    let names: Vec<_> = stdout.split('\0').filter(|n| !n.is_empty()).collect();
    if names.is_empty() || names.len() > CHANGED_MAX || !names.iter().all(|n| safe(n)) {
        return None;
    }
    let list = names.join(" ");
    if list.len() > CHANGED_MAX_BYTES {
        return None;
    }
    Some((u32::try_from(names.len()).ok()?, list))
}

#[cfg(test)]
pub(crate) fn plan<'a>(
    exec: &dyn Executor,
    ws: &Workspace,
    steps: Vec<&'a Step>,
    trigger: &Trigger,
    named: Option<&[String]>,
) -> Vec<(&'a Step, StepPlan)> {
    plan_release(exec, ws, steps, trigger, Purpose::Other, named, None)
}

/// [`plan`], where `release` holds the recipe's release paths.
pub(crate) fn plan_release<'a>(
    exec: &dyn Executor,
    ws: &Workspace,
    steps: Vec<&'a Step>,
    trigger: &Trigger,
    purpose: Purpose,
    named: Option<&[String]>,
    release: Option<&[String]>,
) -> Vec<(&'a Step, StepPlan)> {
    if steps.iter().all(|s| s.paths.is_none() && s.on.is_none()) {
        return steps
            .into_iter()
            .map(|step| (step, StepPlan::default()))
            .collect();
    }
    // A pull request that changes a release path gates as the nightly does (hgl-ai#2441),
    // a same-head rerun (`full`) included. An unavailable comparison stays a pull request:
    // it cannot say it is a release.
    if let (
        Trigger::PullRequest {
            base: Some(base), ..
        },
        Some(paths),
    ) = (trigger, release)
        && let Some(head) = comparison_head(exec, ws, base)
        && compare(exec, &ws.src, Some((base, &head)), paths) == Selection::Matched
    {
        return plan_release(exec, ws, steps, &Trigger::Nightly, purpose, named, None);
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
    // With a recipe that names every path, one changed path nothing names selects every
    // step that has a path filter; a failed query selects them as unavailable (hgl-ai#1742).
    let unnamed = match (trigger, named) {
        (Trigger::PullRequest { full: false, .. }, Some(named))
            if steps.iter().any(|s| s.paths.is_some()) =>
        {
            unnamed_change(exec, ws, comparison, named)
        }
        _ => Some(false),
    };
    plan_for(steps, trigger, purpose, |paths| match unnamed {
        Some(true) => Selection::Unnamed,
        Some(false) => compare(exec, &ws.src, comparison, paths),
        None => Selection::Unavailable,
    })
}

/// The two files that say which steps of a whole repository run, as pathspecs.
const RECIPE_FILES: [&str; 2] = [":(top,glob)recipe.toml", ":(top,glob)tests.toml"];

/// The plan of a change to a whole repository (hgl-ai#3548), and whether it was compared
/// with `base`. No path leaves out a step where the change touches a recipe file, or where
/// any part of the comparison gives no answer. With `release` paths and no comparison,
/// run the union of the full pull-request and nightly plans.
pub(crate) fn plan_whole<'a>(
    exec: &dyn Executor,
    ws: &Workspace,
    steps: Vec<&'a Step>,
    base: Option<&str>,
    (full, purpose): (bool, Purpose),
    named: Option<&[String]>,
    release: Option<&[String]>,
) -> (Vec<(&'a Step, StepPlan)>, bool) {
    let plan =
        |trigger: &Trigger| plan_release(exec, ws, steps.clone(), trigger, purpose, named, None);
    if let Some(base) = base
        && let Some(head) = comparison_head(exec, ws, base)
        && let Some(recipes) = diff_status(
            exec,
            &ws.src,
            Some((base, &head)),
            &RECIPE_FILES.map(String::from),
        )
        && let cut = release.map_or(Selection::Unrelated, |paths| {
            compare(exec, &ws.src, Some((base, &head)), paths)
        })
        && cut != Selection::Unavailable
    {
        let planned = plan(&if cut == Selection::Matched {
            Trigger::Nightly
        } else {
            Trigger::PullRequest {
                base: Some(base.to_owned()),
                full: full || recipes,
            }
        });
        if planned
            .iter()
            .all(|(_, p)| p.selection != Some(Selection::Unavailable))
        {
            return (planned, true);
        }
    }
    let pull_request = Trigger::PullRequest {
        base: None,
        full: full || release.is_some(),
    };
    let mut planned = plan(&pull_request);
    if release.is_some() {
        for ((_, pr), (_, nightly)) in planned.iter_mut().zip(plan(&Trigger::Nightly)) {
            if pr.is_skipped() && !nightly.is_skipped() {
                *pr = nightly;
            }
        }
    }
    (planned, false)
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::build::TriggerSkip;
    use std::collections::BTreeSet;
    use std::path::Path;

    use crate::build::Platform;

    use super::*;
    use crate::exec::{
        Cancel, CargoPaths, Checkout, HostError, Out, Prep, Probe, StepRun, StepSpec,
    };
    use crate::recipe::Recipe;

    #[derive(Default)]
    pub(crate) struct FakeExec {
        pub(crate) sdks: Vec<String>,
        /// Candidate build and test files for a fast-forward comparison.
        pub(crate) placement: Option<(&'static str, &'static str)>,
        pub(crate) diff_changed: bool,
        /// A scripted tree: the paths the change touches. Diffs answer by matching their
        /// pathspecs against it, as git does; without it `diff_changed` answers every diff.
        pub(crate) tree: Option<Vec<&'static str>>,
        /// Each command with this in an argument fails with a usage error.
        pub(crate) fail: Option<&'static str>,
        /// The first argument of each command.
        pub(crate) ran: std::sync::Mutex<Vec<String>>,
    }

    impl Executor for FakeExec {
        fn platform(&self) -> Platform {
            Platform::Linux
        }
        fn kind(&self) -> &'static str {
            "fake"
        }
        fn sdk_names(&self) -> Vec<String> {
            self.sdks.clone()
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
            _: &str,
            _: Option<&CargoPaths>,
            _: crate::exec::FetchInputs<'_>,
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
            _: crate::exec::ArtifactTarget<'_>,
            _: &Cancel,
        ) -> crate::exec::Collected {
            Default::default()
        }
        fn git(&self, _: &str, args: &[&str]) -> Result<Out, HostError> {
            self.ran.lock().unwrap().push(args[0].into());
            if let Some((recipe, tests)) = self.placement {
                let text = match args {
                    ["merge-base", base, _] => Some(*base),
                    ["show", file] if file.ends_with(":recipe.toml") => Some(recipe),
                    ["show", file] if file.ends_with("tests.toml") => Some(tests),
                    // None of the files is in the commit.
                    ["--literal-pathspecs", "ls-tree", ..] => Some(""),
                    _ => None,
                };
                if let Some(text) = text {
                    return Ok(Out {
                        ok: true,
                        code: Some(0),
                        stdout: text.into(),
                        ..Default::default()
                    });
                }
            }
            if self
                .fail
                .is_some_and(|f| args.iter().any(|a| a.contains(f)))
            {
                return Ok(Out {
                    ok: false,
                    code: Some(129),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if args.contains(&"rev-parse") {
                return Ok(Out {
                    ok: true,
                    code: Some(0),
                    stdout: format!("{}\n", "b".repeat(40)),
                    stderr: String::new(),
                });
            }
            if args.contains(&"merge-base") || args[0] == "init" {
                return Ok(Out {
                    ok: true,
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if args.contains(&"--name-only") {
                // Without a filter, a shared input the filters leave out changed too.
                let all = args.last() == Some(&"--");
                return Ok(Out {
                    ok: true,
                    code: Some(0),
                    stdout: if all {
                        "crates/a/src/lib.rs\0crates/a/Cargo.toml\0rust-toolchain.toml\0"
                    } else {
                        "crates/a/src/lib.rs\0crates/a/Cargo.toml\0"
                    }
                    .into(),
                    stderr: String::new(),
                });
            }
            if args.contains(&"diff")
                && let Some(tree) = &self.tree
            {
                let specs = &args[args.iter().position(|a| *a == "--").unwrap() + 1..];
                let touched = tree.iter().any(|p| pathspecs_match(specs, p));
                return Ok(Out {
                    ok: !touched,
                    code: Some(i32::from(touched)),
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

    use super::pathspec::pathspecs_match;

    pub(crate) fn ws() -> Workspace {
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
        let exec = FakeExec {
            diff_changed: true,
            tree: None,
            fail: None,
            ..Default::default()
        };

        let skip = |reason| StepPlan {
            omitted: false,
            selection: None,
            trigger_skip: Some(reason),
            ..Default::default()
        };
        let sel = |selection| StepPlan {
            omitted: false,
            selection: Some(selection),
            trigger_skip: None,
            ..Default::default()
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
            None,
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
            None,
        );
        assert_eq!(full_pr[1].1, skip(TriggerSkip::MainReleaseOnly));
        assert_eq!(full_pr[2].1, skip(TriggerSkip::MainOnly));
        assert_eq!(full_pr[3].1, skip(TriggerSkip::ReleaseOnly));
        assert_eq!(full_pr[4].1, sel(Selection::Full));

        // Main build (Trigger::Full): musl and main-only run; release-only is skipped.
        let main = plan(&exec, &ws(), steps.clone(), &Trigger::Full, None);
        assert_eq!(main[1].1, sel(Selection::Full));
        assert_eq!(main[2].1, StepPlan::default());
        assert_eq!(main[3].1, skip(TriggerSkip::ReleaseOnly));
        assert_eq!(main[4].1, sel(Selection::Full));

        // Release build: musl and release-only run; main-only is skipped.
        let rel = plan(&exec, &ws(), steps, &Trigger::ReleaseTag, None);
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
                tree: None,
                fail: None,
                ..Default::default()
            },
            &ws(),
            steps,
            &Trigger::PullRequest {
                base: Some("a".repeat(40)),
                full: false,
            },
            None,
        );
        // `musl` stays trigger-skipped even though `downstream` needs it, and `prep` stays
        // `Unrelated` because `musl` was skipped by trigger.
        assert_eq!(
            planned[0].1,
            StepPlan {
                omitted: false,
                selection: Some(Selection::Unrelated),
                trigger_skip: None,
                ..Default::default()
            }
        );
        assert_eq!(
            planned[1].1,
            StepPlan {
                omitted: false,
                selection: None,
                trigger_skip: Some(TriggerSkip::MainReleaseOnly),
                ..Default::default()
            }
        );
        assert_eq!(planned[2].1, StepPlan::default());
    }

    /// hgl-ai#1698: only a matched step that asks, on a pull request comparison that is
    /// not full, gets its changed paths; a plain list is all it gets.
    #[test]
    fn changed_paths_go_only_to_a_matched_step_that_asks() {
        let recipe = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "asks"
run = "true"
paths = ["crates/**"]
env = { HGL_AI_TEST_SELECT = "changed-paths" }
[[step]]
name = "plain"
run = "true"
paths = ["crates/**"]
[[step]]
name = "other-value"
run = "true"
paths = ["crates/**"]
env = { HGL_AI_TEST_SELECT = "all" }
[[step]]
name = "no-paths"
run = "true"
env = { HGL_AI_TEST_SELECT = "changed-paths" }
"#,
        )
        .unwrap();
        let steps = recipe.plan(Platform::Linux, None).unwrap();
        let exec = FakeExec {
            diff_changed: true,
            tree: None,
            fail: None,
            ..Default::default()
        };
        let base = "a".repeat(40);
        let pr = |full| Trigger::PullRequest {
            base: Some(base.clone()),
            full,
        };
        let planned = plan(&exec, &ws(), steps.clone(), &pr(false), None);
        let offered = changed_paths(&exec, &ws(), &planned, &pr(false));
        // The step also gets every changed path, so the toolchain file its filter leaves
        // out still widens its choice (r25).
        assert_eq!(
            offered,
            [(
                0,
                Offer {
                    count: 2,
                    under: "crates/a/src/lib.rs crates/a/Cargo.toml".into(),
                    all: "crates/a/src/lib.rs crates/a/Cargo.toml rust-toolchain.toml".into(),
                }
            )]
            .into()
        );
        for trigger in [
            pr(true),
            Trigger::PullRequest {
                base: None,
                full: false,
            },
            Trigger::Full,
            Trigger::Nightly,
        ] {
            let planned = plan(&exec, &ws(), steps.clone(), &trigger, None);
            assert!(
                changed_paths(&exec, &ws(), &planned, &trigger).is_empty(),
                "{trigger:?}"
            );
        }
        // Nothing changed under the filter: the step is omitted, and gets nothing.
        let same = FakeExec {
            diff_changed: false,
            tree: None,
            fail: None,
            ..Default::default()
        };
        let planned = plan(&same, &ws(), steps, &pr(false), None);
        assert!(changed_paths(&same, &ws(), &planned, &pr(false)).is_empty());
    }

    #[test]
    fn a_changed_list_holds_only_plain_names_within_bounds() {
        assert_eq!(
            changed_list("a/b.rs\0c-d_e@1+2.txt\0"),
            Some((2, "a/b.rs c-d_e@1+2.txt".into()))
        );
        for bad in [
            "",
            "\0",
            "a b.rs\0",
            "a\nb\0",
            "a$(x)\0",
            "caf\u{e9}.rs\0",
            "a;b\0",
        ] {
            assert_eq!(changed_list(bad), None, "{bad:?}");
        }
        let many = "a.rs\0".repeat(CHANGED_MAX + 1);
        assert_eq!(changed_list(&many), None);
        let long = format!("{}\0", "a".repeat(CHANGED_MAX_BYTES + 1));
        assert_eq!(changed_list(&long), None);
        let most = "a.rs\0".repeat(CHANGED_MAX);
        assert_eq!(changed_list(&most).map(|(n, _)| n), Some(2_000));
    }

    const NAMED: &str = r#"
repo = "demo"
inert = ["CHANGELOG.md", "notes/**"]
[[step]]
name = "lib"
run = "true"
paths = ["src/**", "Cargo.lock"]
[[step]]
name = "docs"
run = "true"
paths = ["docs/**"]
"#;

    /// The plan of every step of `recipe` for a pull request that touches `changed`.
    fn planned(recipe: &str, changed: &[&'static str], trigger: &Trigger) -> Vec<StepPlan> {
        let recipe = Recipe::parse(recipe).unwrap();
        let steps = recipe.plan(Platform::Linux, None).unwrap();
        let exec = FakeExec {
            diff_changed: false,
            tree: Some(changed.to_vec()),
            fail: None,
            ..Default::default()
        };
        let named = recipe.named_patterns();
        plan(&exec, &ws(), steps, trigger, named.as_deref())
            .into_iter()
            .map(|(_, p)| p)
            .collect()
    }

    fn pr() -> Trigger {
        Trigger::PullRequest {
            base: Some("a".repeat(40)),
            full: false,
        }
    }

    fn picks(plans: &[StepPlan]) -> Vec<Option<Selection>> {
        plans.iter().map(|p| p.selection).collect()
    }

    #[test]
    fn compiler_prs_lint_all_features_and_windows_runs_them_in_full_suites() {
        let recipe =
            Recipe::parse(include_str!("../tests/fixtures/recipes/hgl-compiler.toml")).unwrap();
        for platform in [Platform::Linux, Platform::Macos, Platform::Windows] {
            let steps = recipe.plan(platform, None).unwrap();
            let command = |name: &str, trigger: &Trigger| {
                steps
                    .iter()
                    .find(|s| s.name == name && s.trigger_skip(trigger).is_none())
                    .and_then(|s| s.run_for(platform))
            };
            let lint = command("clippy", &pr()).unwrap();
            assert!(lint.contains("--all-targets --all-features"));
            assert!(lint.contains("-- -D warnings"));
            assert!(!command("test", &pr()).unwrap().contains("--all-features"));
            if platform == Platform::Windows {
                for trigger in [Trigger::Nightly, Trigger::ReleaseTag] {
                    assert!(command("test", &trigger).is_none());
                    assert!(
                        command("test-full", &trigger)
                            .unwrap()
                            .contains("--all-features")
                    );
                }
            }
        }
    }

    #[test]
    fn compiler_nightlies_replace_the_gate_sample_and_native_prs_run_sanitizers() {
        let recipe =
            Recipe::parse(include_str!("../tests/fixtures/recipes/hgl-compiler.toml")).unwrap();
        for (platform, prefix) in [(Platform::Linux, ""), (Platform::Macos, "macos-")] {
            let steps = recipe.plan(platform, None).unwrap();
            let selected = |trigger: &Trigger, path| {
                let exec = FakeExec {
                    diff_changed: false,
                    tree: Some(vec![path]),
                    fail: None,
                    ..Default::default()
                };
                plan(
                    &exec,
                    &ws(),
                    steps.clone(),
                    trigger,
                    recipe.named_patterns().as_deref(),
                )
                .into_iter()
                .filter(|(_, p)| !p.is_skipped())
                .map(|(s, _)| (s.name.as_str(), s.run_for(platform).unwrap()))
                .collect::<std::collections::BTreeMap<_, _>>()
            };
            let plain = format!("{prefix}sdk-plain");
            let full = format!("{prefix}sdk-full");
            let sample = format!("{prefix}sdk-sanitize");
            let sanitized_full = format!("{sample}-full");
            let core = "macos-core-cases-sanitize";
            let runtime =
                ["runtime-sanitize", "runtime-sanitize-test"].map(|name| format!("{prefix}{name}"));
            for (path, native, core_input) in [
                ("crates/hgl_source/src/lib.rs", false, true),
                ("crates/hgl_diagnostics/src/lib.rs", false, true),
                ("crates/hgl_lexer/src/lib.rs", false, true),
                ("crates/hgl_parser/src/lib.rs", false, true),
                ("crates/hgl_runner/src/lib.rs", false, true),
                ("crates/hgl_build_tool/src/main.rs", false, true),
                ("crates/hgl_build_tool/src/core_gate.rs", false, true),
                ("crates/hgl_parser/tests/parse.rs", false, false),
                ("README.md", false, false),
                ("runtime/hgraph/src/a.cpp", true, true),
                ("crates/hgl_hgraph_driver/src/hgraph.rs", true, true),
                ("HGRAPH_TAG", true, true),
                ("crates/hgl_hgraph/src/emit.rs", true, true),
                ("crates/hgl_cpp/src/emit.rs", true, true),
                ("crates/hgl_cli/tests/hgraph/gate.txt", true, false),
                ("crates/hgl_hgraph/tests/emit.rs", true, false),
                ("crates/hgl_lower/src/lib.rs", false, true),
                ("crates/hgl_analyser/src/lib.rs", false, true),
                ("crates/hgl_analyser/tests/calls.rs", false, false),
                ("spec/hgl_core", false, true),
                ("Cargo.lock", true, true),
            ] {
                let gate = selected(&pr(), path);
                assert!(gate["test"].contains("cargo test --workspace"));
                assert!(!gate["test"].contains("--features nightly"));
                assert!(!gate[plain.as_str()].contains("--full"));
                assert!(!gate.contains_key("test-full") && !gate.contains_key(full.as_str()));
                assert!(!gate.contains_key(sanitized_full.as_str()));
                assert_eq!(
                    gate.contains_key(sample.as_str()),
                    native,
                    "{sample} {path}"
                );
                assert_eq!(
                    gate.contains_key(core),
                    platform == Platform::Macos && core_input,
                    "{core} {path}"
                );
                for name in &runtime {
                    assert_eq!(gate.contains_key(name.as_str()), native, "{name} {path}");
                }
            }
            let native = selected(&pr(), "runtime/hgraph/src/a.cpp");
            let run = native[sample.as_str()];
            assert!(run.contains("gate=crates/hgl_cli/tests/$target/gate.txt"));
            assert!(run.contains(r#"if [ -f "$gate" ]; then"#));
            assert!(run.contains("set -- --exact"));
            assert!(run.contains(r#"set -- "$@" "$name""#));
            assert!(run.contains(
                r#"-- --ignored --test-threads="$cases" --format=pretty --color=never "$@""#
            ));
            assert!(run.contains(r#"[ -s "$results/passed" ]"#));
            assert!(run.contains(r#"diff -u "$results/expected" "$results/actual""#));
            assert!(run.contains("CMAKE_BUILD_PARALLEL_LEVEL=$((jobs / cases))"));
            let step = |name: &str| steps.iter().find(|s| s.name == name).unwrap();
            let gate_step = step(&sample);
            let full_step = step(&sanitized_full);
            assert_eq!(gate_step.env, full_step.env);
            assert!(gate_step.env["HGL_CPP_FLAGS"].contains("-fsanitize=address,undefined"));
            assert_eq!(full_step.address_limit, Some(false));
            for trigger in [Trigger::Full, Trigger::WorkflowDispatch] {
                let all = selected(&trigger, "README.md");
                assert_eq!(all.contains_key(core), platform == Platform::Macos);
            }
            for trigger in [Trigger::Nightly, Trigger::ReleaseTag] {
                let all = selected(&trigger, "README.md");
                assert!(all["test-full"].contains("--features nightly"));
                let sdk = all[full.as_str()];
                assert!(sdk.contains("set -- --full"));
                assert!(sdk.contains(r#""$script" "$jobs" "$cases" "$@""#));
                assert!(!all.contains_key("test") && !all.contains_key(plain.as_str()));
                assert!(!all.contains_key(sample.as_str()));
                assert_eq!(all[sanitized_full.as_str()], sdk);
                assert_eq!(all.contains_key(core), platform == Platform::Macos);
                assert!(runtime.iter().all(|name| all.contains_key(name.as_str())));
            }
        }
    }

    /// hgl-ai#2441: a pull request that changes a release path runs the nightly's steps on
    /// each platform, and any other pull request keeps the reduced gate.
    #[test]
    fn a_release_cut_gates_as_the_nightly_and_other_prs_keep_the_reduced_gate() {
        // The shape of a compiler recipe: the reduced gate's steps beside the nightly's.
        let recipe = Recipe::parse(
            r#"
repo = "demo"
[release]
paths = ["docs/releases"]
steps = ["test-full", "sdk-full", "macos-sdk-full"]
[[step]]
name = "fmt"
run = "true"
[[step]]
name = "test"
on = ["main", "pull-request"]
run = "true"
[[step]]
name = "test-full"
on = ["nightly", "release"]
run = "true"
[[step]]
name = "sdk-plain"
on = ["pull-request"]
platforms = ["linux"]
run = "true"
[[step]]
name = "sdk-full"
on = ["nightly", "release"]
platforms = ["linux"]
run = "true"
[[step]]
name = "macos-sdk-plain"
on = ["pull-request"]
platforms = ["macos"]
run = "true"
[[step]]
name = "macos-sdk-full"
on = ["nightly", "release"]
platforms = ["macos"]
run = "true"
"#,
        )
        .unwrap();
        let release = recipe.release.as_ref().unwrap();
        for (platform, prefix) in [(Platform::Linux, ""), (Platform::Macos, "macos-")] {
            let steps = recipe.plan(platform, None).unwrap();
            let ran = |trigger: &Trigger, path: &'static str| {
                let exec = FakeExec {
                    diff_changed: false,
                    tree: Some(vec![path]),
                    fail: None,
                    ..Default::default()
                };
                plan_release(
                    &exec,
                    &ws(),
                    steps.clone(),
                    trigger,
                    Purpose::Other,
                    recipe.named_patterns().as_deref(),
                    Some(&release.globs()),
                )
                .into_iter()
                .filter(|(_, p)| !p.is_skipped())
                .map(|(s, _)| s.name.clone())
                .collect::<std::collections::BTreeSet<_>>()
            };
            let held = release.steps_on(&recipe, platform);
            // The ordinary gate and its same-head rerun (`full`) both switch.
            for trigger in [
                pr(),
                Trigger::PullRequest {
                    base: Some("a".repeat(40)),
                    full: true,
                },
            ] {
                assert_eq!(held.len(), 2, "{held:?}");
                for path in [
                    "docs/releases/2026.12.6.md",
                    "docs/releases/2026.12.6/guards.hgl",
                ] {
                    let cut = ran(&trigger, path);
                    for name in &held {
                        assert!(cut.contains(*name), "{prefix} {path}: {name}");
                    }
                    assert!(!cut.contains("test") && !cut.contains(&format!("{prefix}sdk-plain")));
                }
                for path in ["README.md", "crates/lib.rs", "docs/releases.md"] {
                    let gate = ran(&trigger, path);
                    assert!(gate.contains("test"), "{prefix} {path}");
                    assert!(
                        held.iter().all(|name| !gate.contains(*name)),
                        "{prefix} {path}"
                    );
                }
            }
        }
    }

    #[test]
    fn manual_and_scheduled_suites_ignore_paths_without_widening_a_pr() {
        let recipe = r#"
repo = "demo"
[[step]]
name = "integration"
on = ["nightly", "release"]
paths = ["src/**"]
run = "true"
"#;
        for (trigger, why) in [
            (Trigger::Nightly, Selection::Nightly),
            (Trigger::ReleaseTag, Selection::ReleaseTag),
            (Trigger::Manual, Selection::Full),
        ] {
            let steps = planned(recipe, &[], &trigger);
            assert_eq!(picks(&steps), [Some(why)]);
            assert!(!steps[0].is_skipped());
        }
        for trigger in [
            pr(),
            Trigger::PullRequest {
                base: None,
                full: true,
            },
            Trigger::Full,
        ] {
            assert!(planned(recipe, &["src/a.rs"], &trigger)[0].is_skipped());
        }
    }

    #[test]
    fn a_change_under_a_steps_paths_runs_that_step_and_skips_the_other() {
        let p = planned(NAMED, &["src/a.rs"], &pr());
        assert_eq!(
            picks(&p),
            [Some(Selection::Matched), Some(Selection::Unrelated)]
        );
        assert!(!p[0].is_skipped() && p[1].is_skipped());
    }

    #[test]
    fn a_change_to_an_inert_file_runs_no_step() {
        for changed in [
            &["CHANGELOG.md"][..],
            &["notes/2026/a.md"],
            &["CHANGELOG.md", "notes/b.md"],
        ] {
            let p = planned(NAMED, changed, &pr());
            assert_eq!(
                picks(&p),
                [Some(Selection::Unrelated), Some(Selection::Unrelated)],
                "{changed:?}"
            );
            assert!(p.iter().all(|p| p.is_skipped()), "{changed:?}");
        }
    }

    #[test]
    fn a_change_to_a_file_no_step_or_inert_pattern_names_runs_every_step() {
        for changed in [
            &["README.md"][..],
            &["docs.md"],
            &["src/a.rs", "README.md"],
            &["CHANGELOG.md", "tools/x.sh"],
            &["notes.txt"],
        ] {
            let p = planned(NAMED, changed, &pr());
            assert_eq!(
                picks(&p),
                [Some(Selection::Unnamed), Some(Selection::Unnamed)],
                "{changed:?}"
            );
            assert!(p.iter().all(|p| !p.is_skipped()), "{changed:?}");
        }
    }

    #[test]
    fn a_recipe_without_inert_selects_by_paths_alone_as_before() {
        let before = NAMED.replace("inert = [\"CHANGELOG.md\", \"notes/**\"]\n", "");
        let p = planned(&before, &["README.md"], &pr());
        assert_eq!(
            picks(&p),
            [Some(Selection::Unrelated), Some(Selection::Unrelated)]
        );
        let p = planned(&before, &["docs/a.md"], &pr());
        assert_eq!(
            picks(&p),
            [Some(Selection::Unrelated), Some(Selection::Matched)]
        );
    }

    #[test]
    fn an_empty_inert_list_names_only_what_the_steps_name() {
        let r = NAMED.replace("inert = [\"CHANGELOG.md\", \"notes/**\"]", "inert = []");
        assert_eq!(
            picks(&planned(&r, &["CHANGELOG.md"], &pr())),
            [Some(Selection::Unnamed), Some(Selection::Unnamed)]
        );
        assert_eq!(
            picks(&planned(&r, &["Cargo.lock"], &pr())),
            [Some(Selection::Matched), Some(Selection::Unrelated)]
        );
    }

    #[test]
    fn steps_without_paths_run_whatever_the_change_and_stay_unmarked() {
        let r = format!("{NAMED}[[step]]\nname = \"always\"\nrun = \"true\"\n");
        for changed in [&["CHANGELOG.md"][..], &["README.md"]] {
            let p = planned(&r, changed, &pr());
            assert_eq!(p[2], StepPlan::default(), "{changed:?}");
        }
    }

    #[test]
    fn every_other_trigger_and_an_unavailable_comparison_keep_their_reasons() {
        for (trigger, want) in [
            (Trigger::ReleaseTag, Selection::ReleaseTag),
            (Trigger::Nightly, Selection::Nightly),
            (Trigger::WorkflowDispatch, Selection::WorkflowDispatch),
            (Trigger::Full, Selection::Full),
            (
                Trigger::PullRequest {
                    base: Some("a".repeat(40)),
                    full: true,
                },
                Selection::Full,
            ),
            (
                Trigger::PullRequest {
                    base: None,
                    full: false,
                },
                Selection::Unavailable,
            ),
        ] {
            let p = planned(NAMED, &["CHANGELOG.md"], &trigger);
            assert_eq!(picks(&p), [Some(want), Some(want)], "{trigger:?}");
            assert!(p.iter().all(|p| !p.is_skipped()), "{trigger:?}");
        }
    }

    #[test]
    fn a_failed_comparison_runs_every_step() {
        let recipe = Recipe::parse(NAMED).unwrap();
        let steps = recipe.plan(Platform::Linux, None).unwrap();
        let exec = FakeExec {
            diff_changed: false,
            tree: None,
            fail: Some("diff"),
            ..Default::default()
        };
        let out = plan(
            &exec,
            &ws(),
            steps,
            &pr(),
            recipe.named_patterns().as_deref(),
        );
        assert!(
            out.iter()
                .all(|(_, p)| p.selection == Some(Selection::Unavailable) && !p.is_skipped())
        );
    }
}

#[cfg(test)]
#[path = "../tests/support/pathspec.rs"]
mod pathspec;
