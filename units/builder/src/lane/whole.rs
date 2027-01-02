//! One plan for the steps of a whole repository, those of `recipe.toml` and those of
//! `tests.toml` (hgl-ai#3548). The driver and the tester follow it.
use super::Lane;
use crate::{
    build::StepSelection,
    exec::{Executor, Workspace},
    recipe::{Recipe, RecipeError, Step},
    selection::{self, Purpose, StepPlan},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub struct Whole {
    /// The commit that the change was compared with. `None`: that was not possible.
    pub compared: Option<String>,
    /// One row for each step of `tests.toml` for this platform and processor.
    pub test_plan: Value,
    /// Each step of `recipe.toml` for this platform and processor, by name.
    pub steps: BTreeMap<String, StepPlan>,
    pub left_for_train: bool,
    /// What the plan follows from besides the tree and the landed recipe.
    pub input: Option<Value>,
}

impl Whole {
    pub(super) fn bind_proof(&self, inputs: &mut Value, base: Option<&str>, id: &str) {
        let mut proof = json!({"base_sha":base,"compared":self.compared});
        let compared = self.compared.as_deref();
        if compared.is_none() || (base.is_some() && base != compared) {
            proof["unshared"] = id.into();
        }
        inputs["repository_proof"] = proof;
    }
}

/// Only a gate or Ready build of the unit `repository` has a plan of both files.
pub(super) fn planned(unit: &str, purpose: &str) -> bool {
    unit == crate::unit::REPOSITORY && matches!(purpose, "gate" | "ready")
}

/// A step by its name: the plan and the results of both files have no other key.
fn distinct(recipe: &Recipe, tests: &Recipe) -> Result<(), RecipeError> {
    let both = |s: &&Step| tests.steps.iter().any(|t| t.name == s.name);
    match recipe.steps.iter().find(both) {
        Some(s) => Err(RecipeError::Invalid(format!(
            "step {} is in both recipe.toml and tests.toml",
            s.name
        ))),
        None => Ok(()),
    }
}

fn row(step: &Step, plan: StepPlan) -> Value {
    let mut row = json!({"name":step.name});
    if let Some(why) = plan.trigger_skip {
        row["trigger_skip"] = json!(why);
        if let Some(left_for) = plan.left_for {
            row["left_for"] = json!(left_for);
        }
    } else if plan.is_skipped() {
        row["selection"] = json!(StepSelection::Unrelated);
    }
    row
}

fn plan(
    exec: &dyn Executor,
    ws: &Workspace,
    arch: &str,
    (recipe, tests): (&Recipe, &Recipe),
    base: Option<String>,
    (full, purpose): (bool, Purpose),
) -> Whole {
    let platform = exec.platform();
    let here = |s: &&Step| s.applies(platform) && s.on_arch(Some(arch));
    let mut steps: Vec<_> = recipe.steps.iter().filter(here).collect();
    let builds = steps.len();
    steps.extend(tests.steps.iter().filter(here));
    // `inert` of recipe.toml counts for both files, and so do the paths of all steps.
    let named = recipe.named_patterns().map(|mut named| {
        named.extend(tests.steps.iter().flat_map(|s| s.paths.clone()).flatten());
        named
    });
    let release = tests.release.as_ref().map(|r| r.globs());
    let (rows, compared) = selection::plan_whole(
        exec,
        ws,
        steps,
        base.as_deref(),
        (full, purpose),
        named.as_deref(),
        release.as_deref(),
    );
    let compared = base.filter(|_| compared);
    let mut all = recipe.steps.iter().chain(&tests.steps);
    let input = (release.is_some() || all.any(|s| s.paths.is_some())).then(|| {
        let mut input = json!({"compared":compared,"full":full});
        if release.is_some() && compared.is_none() {
            // Work from the old nightly-only fallback cannot prove this plan.
            input["triggers"] = json!(["pull-request", "nightly"]);
        }
        input
    });
    let (builds, tests) = rows.split_at(builds);
    Whole {
        compared,
        left_for_train: rows.iter().any(|(_, p)| p.left_for.is_some()),
        test_plan: tests.iter().map(|(s, p)| row(s, *p)).collect(),
        steps: builds.iter().map(|(s, p)| (s.name.clone(), *p)).collect(),
        input,
    }
}

fn tests_of(text: &str) -> Result<Recipe> {
    Recipe::test_plan(text).map_err(|e| match e.told() {
        RecipeError::Parse(place) => anyhow::anyhow!("tests.toml: {place}"),
        e => anyhow::anyhow!("tests.toml: {e}"),
    })
}

impl Lane {
    /// Use the landed build recipe and the verified checkout's tests.
    /// Only a head-only Ready compares from where the branch left main.
    pub(super) fn plan_whole(
        &self,
        ws: &Workspace,
        landed: &Recipe,
        candidate: &Recipe,
        main: &str,
        run: (bool, Purpose),
    ) -> Result<Whole> {
        let text = self.git(&ws.src, &["show", "HEAD:tests.toml"]);
        let text = text.ok().context("no tests.toml at the root")?;
        let tests = tests_of(&text)?;
        ensure!(
            tests.repo == landed.repo
                && tests
                    .unit
                    .as_ref()
                    .is_none_or(|u| Some(u) == landed.unit.as_ref()),
            "tests.toml names another unit or repository"
        );
        for recipe in [landed, candidate] {
            distinct(recipe, &tests)?;
        }
        let base = self.merge_base(ws, main)?;
        let exec = self.exec.as_ref();
        Ok(plan(exec, ws, &self.arch, (landed, &tests), base, run))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::tests::{FakeExec, ws};

    const BUILD: &str = r#"
repo = "demo"
unit = "repository"
inert = ["notes/**"]
[[step]]
name = "compile"
run = "true"
paths = ["src/**"]
[[step]]
name = "manual"
run = "true"
paths = ["docs/**"]
[[step]]
name = "sdk"
run = "true"
on = ["nightly", "release"]
"#;
    const TESTS: &str = r#"
repo = "demo"
unit = "repository"
[[step]]
name = "unit"
run = "true"
paths = ["src/**", "tests/**"]
[[step]]
name = "links"
run = "true"
paths = ["docs/**"]
[[step]]
name = "full"
run = "true"
on = ["nightly", "release"]
[[step]]
name = "mac"
run = "true"
platforms = ["macos"]
[[step]]
name = "arm"
run = "true"
arch = ["aarch64"]
"#;
    const RELEASE: &str = "[release]\npaths = [\"releases\"]\nsteps = [\"full\", \"mac\"]\n";

    fn base() -> Option<String> {
        Some("a".repeat(40))
    }

    fn whole(tests: &str, exec: &FakeExec, base: Option<String>, full: bool) -> Whole {
        let files = [BUILD, tests].map(|text| Recipe::parse(text).unwrap());
        plan(
            exec,
            &ws(),
            "x86_64",
            (&files[0], &files[1]),
            base,
            (full, Purpose::Ready),
        )
    }

    fn change(paths: &[&'static str]) -> FakeExec {
        FakeExec {
            tree: Some(paths.to_vec()),
            ..Default::default()
        }
    }

    /// The steps of both files that run.
    fn runs(w: &Whole) -> Vec<String> {
        let tests = w.test_plan.as_array().unwrap().iter();
        let tests = tests.filter(|row| row.as_object().unwrap().len() == 1);
        let builds = w.steps.iter().filter(|(_, p)| !p.is_skipped());
        let builds = builds.map(|(name, _)| name.clone());
        builds
            .chain(tests.map(|row| row["name"].as_str().unwrap().into()))
            .collect()
    }

    #[test]
    fn a_path_leaves_out_the_steps_of_both_files_that_it_does_not_name() {
        let w = whole(TESTS, &change(&["src/a.rs"]), base(), false);
        assert_eq!(w.compared, base());
        assert_eq!(runs(&w), ["compile", "unit"]);
        assert_eq!(w.steps["compile"].selection, Some(StepSelection::Matched));
        assert_eq!(w.steps["manual"].selection, Some(StepSelection::Unrelated));
        assert!(w.steps["sdk"].trigger_skip.is_some());
        // No row for a step of another platform or processor.
        assert_eq!(
            w.test_plan,
            json!([{"name":"unit"}, {"name":"links","selection":"unrelated"},
                {"name":"full","trigger_skip":"trigger-mismatch"}])
        );
    }

    #[test]
    fn train_uses_pull_request_paths_only_at_gate() {
        let file = |name: &str| {
            Recipe::parse(&format!(
                r#"
repo = "demo"
[[step]]
name = "{name}"
on = ["pull-request"]
run = "true"
[[step]]
name = "{name}-slow"
on = ["train"]
paths = ["src/**"]
run = "true"
"#
            ))
            .unwrap()
        };
        let build = file("build");
        let tests = file("test");
        let run = |tests: &Recipe, purpose, path, base| {
            plan(
                &change(&[path]),
                &ws(),
                "x86_64",
                (&build, tests),
                base,
                (false, purpose),
            )
        };
        let ready = run(&tests, Purpose::Ready, "src/a", base());
        assert_eq!(runs(&ready), ["build", "test"]);
        assert!(ready.left_for_train);
        let slow = ready.steps["build-slow"];
        assert_eq!(
            slow.trigger_skip,
            Some(crate::build::TriggerSkip::TriggerMismatch)
        );
        assert_eq!(slow.left_for, Some(crate::build::LeftFor::Train));
        assert_eq!(
            ready.test_plan[1],
            json!({
                "name":"test-slow","trigger_skip":"trigger-mismatch","left_for":"train"
            })
        );

        let gate = run(&tests, Purpose::Gate, "src/a", base());
        assert!(!gate.left_for_train);
        assert_eq!(runs(&gate), ["build", "build-slow", "test", "test-slow"]);
        assert_eq!(
            gate.steps["build-slow"].selection,
            Some(StepSelection::Matched)
        );
        let unrelated = run(&tests, Purpose::Gate, "docs/a", base());
        assert_eq!(runs(&unrelated), ["build", "test"]);
        assert_eq!(
            unrelated.test_plan[1],
            json!({"name":"test-slow","selection":"unrelated"})
        );

        let tests = Recipe::parse(&format!(
            "{TESTS}{RELEASE}[[step]]\nname='test-slow'\nrun='true'\non=['train']\n"
        ))
        .unwrap();
        for purpose in [Purpose::Ready, Purpose::Gate] {
            let cut = run(&tests, purpose, "releases", base());
            assert!(!cut.left_for_train);
            assert_eq!(runs(&cut), ["unit", "links", "full"]);
            let unknown = run(&tests, purpose, "src/a", None);
            assert_eq!(unknown.left_for_train, purpose == Purpose::Ready);
            for name in ["build-slow", "test-slow"] {
                assert_eq!(
                    runs(&unknown).iter().any(|s| s == name),
                    purpose == Purpose::Gate
                );
            }
        }
    }

    #[test]
    fn inert_and_the_paths_of_either_file_count_for_both() {
        let of = |path| runs(&whole(TESTS, &change(&[path]), base(), false));
        assert!(of("notes/a.md").is_empty());
        // Only tests.toml names it.
        assert_eq!(of("tests/a.rs"), ["unit"]);
        // Neither file names it.
        assert_eq!(of("other"), ["compile", "manual", "unit", "links"]);
    }

    #[test]
    fn a_change_of_either_recipe_file_leaves_out_no_step_by_a_path() {
        for file in ["recipe.toml", "tests.toml"] {
            for full in [false, true] {
                let w = whole(TESTS, &change(&[file]), base(), full);
                assert_eq!(runs(&w), ["compile", "manual", "unit", "links"], "{file}");
                assert_eq!(w.steps["manual"].selection, Some(StepSelection::Full));
                assert_eq!(w.compared, base());
            }
        }
        // A file of that name elsewhere is no recipe.
        let w = whole(TESTS, &change(&["docs/tests.toml"]), base(), false);
        assert_eq!(runs(&w), ["manual", "links"]);
    }

    #[test]
    fn kept_full_gate_preserves_selections_skips_and_synthetic_packing() {
        use crate::lane::compile;
        let text = BUILD
            .replacen(
                "run = \"true\"",
                "run = \"cargo test --no-run --message-format=json\"\nparser = \"cargo\"",
                1,
            )
            .replace("run = \"true\"", "run = \"cargo check\"");
        let tests = Recipe::test_plan(&format!("{TESTS}{RELEASE}")).unwrap();
        for cut in [false, true] {
            let mut recipe = Recipe::parse(&text).unwrap();
            let exec = change(&[if cut { "releases/1.md" } else { "src/a.rs" }]);
            let w = plan(
                &exec,
                &ws(),
                "x86_64",
                (&recipe, &tests),
                base(),
                (true, Purpose::Gate),
            );
            let mut b = json!({"purpose":"gate","unit":"repository","base":base(),"full":true,"compile_only":{"keep":{},"quick_steps":["manual"]}});
            if cut {
                b["compile_only"]["quick_steps"] = json!(["manual", "sdk"]);
            }
            let proof = compile::evidence(&recipe, Some(&w), true, &b, "tree", 1);
            compile::select_for(
                &mut recipe,
                &b,
                crate::build::Platform::Linux,
                Some(&w),
                false,
            )
            .unwrap();
            assert_eq!(recipe.steps.len(), 3);
            assert_eq!(w.compared, base());
            assert_eq!(proof["build"][0]["name"], "checks-change");
            assert_eq!(
                proof["build"][4]["selection"],
                if cut { "nightly" } else { "full" }
            );
            assert_eq!(
                proof["build"][6]["status"],
                if cut { "pass" } else { "skipped" }
            );
            assert_eq!(proof["build"][6]["trigger_skip"].is_string(), !cut);
            assert_eq!(proof["build"][7], json!({"name":"pack","status":"pass"}));
            assert_eq!(proof["tests"], w.test_plan);
            assert_eq!(proof["tests"][2]["trigger_skip"].is_string(), !cut);
        }
    }

    #[test]
    fn a_change_of_a_release_path_runs_the_nights_steps() {
        let tests = format!("{TESTS}{RELEASE}");
        let every = ["compile", "manual", "sdk", "unit", "links", "full"];
        for cut in [
            &["releases/1.md"][..],
            &["releases"],
            &["releases/1.md", "tests.toml"],
        ] {
            let w = whole(&tests, &change(cut), base(), false);
            assert_eq!(runs(&w), every, "{cut:?}");
            assert_eq!(w.compared, base());
        }
        let w = whole(&tests, &change(&["src/a.rs"]), base(), false);
        assert_eq!(runs(&w), ["compile", "unit"]);
    }

    #[test]
    fn without_a_comparison_no_path_leaves_out_a_step_and_a_release_cannot_be_ruled_out() {
        let release = format!("{TESTS}{RELEASE}");
        let failing = |fail| FakeExec {
            fail: Some(fail),
            ..change(&["src/a.rs"])
        };
        for (why, exec, base) in [
            ("no base", change(&["src/a.rs"]), None),
            ("a head not on the base", failing("merge-base"), base()),
            ("a failed diff", failing("diff"), base()),
            ("one failed diff", failing(":(top,glob)docs/**"), base()),
            ("an unknown head", failing("rev-parse"), base()),
        ] {
            let w = whole(TESTS, &exec, base.clone(), false);
            assert_eq!(w.compared, None, "{why}");
            assert_eq!(runs(&w), ["compile", "manual", "unit", "links"], "{why}");
            assert_eq!(w.input, Some(json!({"compared":null,"full":false})));
            let w = whole(&release, &exec, base, false);
            assert_eq!(w.compared, None, "{why}");
            let every = ["compile", "manual", "sdk", "unit", "links", "full"];
            assert_eq!(runs(&w), every, "{why}");
        }
        let w = whole(&release, &failing(":(top,glob)releases"), base(), false);
        assert_eq!((w.compared, w.steps["sdk"].is_skipped()), (None, false));
    }

    #[test]
    fn a_failed_release_diff_keeps_both_triggers_in_the_test_plan() {
        let build = "repo = 'demo'\n[[step]]\nname = 'compile'\nrun = 'true'\n";
        let tests = "
repo = 'demo'
[release]
paths = ['releases']
steps = ['full']
[[step]]
name = 'full'
on = ['nightly']
run = 'true'
[[step]]
name = 'quick'
on = ['pull-request']
run = 'true'
[[step]]
name = 'publish'
on = ['release']
run = 'true'
";
        let files = [build, tests].map(|text| Recipe::parse(text).unwrap());
        let exec = FakeExec {
            fail: Some(":(top,glob)releases"),
            ..change(&["src/a", "src/b"])
        };
        let w = plan(
            &exec,
            &ws(),
            "x86_64",
            (&files[0], &files[1]),
            base(),
            (false, Purpose::Ready),
        );
        assert_eq!(w.compared, None);
        assert_eq!(runs(&w), ["compile", "full", "quick"]);
        let publish = &w.test_plan[2];
        assert_eq!(publish["name"], "publish");
        assert_eq!(publish["trigger_skip"], "release-only");
        let input = w.input.unwrap();
        assert!(input["compared"].is_null());
        assert_eq!(input["full"], false);
        assert_eq!(input["triggers"], json!(["pull-request", "nightly"]));
    }

    #[test]
    fn the_work_follows_the_comparison_only_where_the_plan_does() {
        let files = |build: &str, tests: &str| {
            let files = [build, tests].map(|text| Recipe::parse(text).unwrap());
            let exec = change(&["src/a.rs"]);
            let w = plan(
                &exec,
                &ws(),
                "x86_64",
                (&files[0], &files[1]),
                base(),
                (false, Purpose::Ready),
            );
            assert_eq!(w.compared, base());
            w.input
        };
        let (build, tests) = (plain("build"), plain("test"));
        let input = Some(json!({"compared":base(),"full":false}));
        assert_eq!(files(&build, &tests), None);
        assert_eq!(files(&format!("{build}paths=['a']\n"), &tests), input);
        assert_eq!(files(&build, &format!("{tests}paths=['a']\n")), input);
        let release = "[release]\npaths=['releases']\nsteps=['test']\n";
        assert_eq!(files(&build, &format!("{tests}{release}")), input);

        let unavailable = whole(TESTS, &change(&["src/a.rs"]), None, false);
        let mut first = json!({});
        let mut second = json!({});
        unavailable.bind_proof(&mut first, None, "first");
        unavailable.bind_proof(&mut second, None, "second");
        assert_ne!(first, second);
    }

    fn plain(name: &str) -> String {
        let step =
            "repo='demo'\n[[step]]\nname='STEP'\nrun='true'\non=['nightly','pull-request']\n";
        step.replace("STEP", name)
    }

    #[test]
    fn a_line_that_tests_toml_cannot_have_is_told_by_its_place() {
        let text = "repo = 'demo'\n\n[env]\nSERVICE_URL = 'private-value' oops\n";
        let error = format!("{:?}", tests_of(text).unwrap_err());
        let place = error.lines().next().unwrap();
        assert!(place.starts_with("tests.toml: TOML parse error at line 4, column "));
        assert!(
            !error.contains("private-value") && !error.contains("oops"),
            "{error}"
        );
        let error = tests_of(&TESTS.replace("unit = \"repository\"", "unit = '../a'")).unwrap_err();
        assert_eq!(error.to_string(), "tests.toml: recipe: invalid unit");
    }

    #[test]
    fn a_typed_error_in_tests_toml_keeps_its_place_when_compile_is_ignored() {
        let text = "repo = 'demo'\n[[step]]\nname = 'test'\ncompile = ['unknown']\nrun = 47283\n";
        let error = format!("{:?}", tests_of(text).unwrap_err());
        assert!(
            error.starts_with("tests.toml: TOML parse error at line 5, column "),
            "{error}"
        );
        assert!(!error.contains("47283"), "{error}");
    }

    #[test]
    fn a_name_in_both_files_is_an_error_of_the_recipe() {
        let [build, tests] = [BUILD, TESTS].map(|text| Recipe::parse(text).unwrap());
        assert_eq!(distinct(&build, &tests), Ok(()));
        let tests = Recipe::parse(&TESTS.replace("\"mac\"", "\"manual\"")).unwrap();
        let error = distinct(&build, &tests).unwrap_err().to_string();
        assert_eq!(
            error,
            "recipe: step manual is in both recipe.toml and tests.toml"
        );
    }

    #[test]
    fn only_a_gate_or_ready_build_of_a_whole_repository_is_planned() {
        for purpose in ["gate", "ready", "iterate", "custom", "artifact", "release"] {
            let proof = matches!(purpose, "gate" | "ready");
            assert_eq!(planned("repository", purpose), proof, "{purpose}");
            assert!(!planned("builder", purpose));
        }
    }
}
