//! One plan for the steps of a whole repository, those of `recipe.toml` and those of
//! `tests.toml` (hgl-ai#3548). The driver and the tester follow it.
use super::Lane;
use crate::{
    build::StepSelection,
    exec::{Executor, Workspace},
    recipe::{Recipe, RecipeError, Step},
    selection::{self, StepPlan},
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
    full: bool,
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
        full,
        named.as_deref(),
        release.as_deref(),
    );
    let compared = base.filter(|_| compared);
    let mut all = recipe.steps.iter().chain(&tests.steps);
    let input = (release.is_some() || all.any(|s| s.paths.is_some()))
        .then(|| json!({"compared":compared,"full":full}));
    let (builds, tests) = rows.split_at(builds);
    Whole {
        compared,
        test_plan: tests.iter().map(|(s, p)| row(s, *p)).collect(),
        steps: builds.iter().map(|(s, p)| (s.name.clone(), *p)).collect(),
        input,
    }
}

fn tests_of(text: &str) -> Result<Recipe> {
    Recipe::parse(text).map_err(|e| match e.told() {
        RecipeError::Parse(place) => anyhow::anyhow!("tests.toml: {place}"),
        e => anyhow::anyhow!("tests.toml: {e}"),
    })
}

impl Lane {
    /// The plan of the prepared checkout by the `landed` recipe. `main` is the fetched
    /// one. A gate has a prepared base, and Ready starts from where its branch left main.
    pub(super) fn plan_whole(
        &self,
        ws: &Workspace,
        landed: &Recipe,
        candidate: &Recipe,
        main: &str,
        full: bool,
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
        // The candidate's own recipe.toml counts once it has landed. No later gate
        // could pass with a name in both.
        for recipe in [landed, candidate] {
            distinct(recipe, &tests)?;
        }
        let base = self.merge_base(ws, main)?;
        let exec = self.exec.as_ref();
        Ok(plan(exec, ws, &self.arch, (landed, &tests), base, full))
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
        plan(exec, &ws(), "x86_64", (&files[0], &files[1]), base, full)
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
                false,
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

    #[tokio::test(start_paused = true)]
    async fn a_plain_train_replays_only_a_producer_that_proves_its_base() {
        use crate::admit::{Identity, LaneFacts};
        use crate::exec::Cancel;
        use crate::service::admit_work;
        use hgl_ai_kit::hub::{Hub, memory::MemoryHub};

        let (hub, _) = MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let h = hub.connect("builder");
        let [build, tests] = [plain("build"), plain("test")].map(|s| Recipe::parse(&s).unwrap());
        let exec = change(&["src/a.rs"]);
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let record = |id: &str, base: &str| {
            let whole = plan(
                &exec,
                &ws(),
                "x86_64",
                (&build, &tests),
                Some(base.into()),
                false,
            );
            assert!(whole.input.is_none());
            assert!(build.steps.iter().all(|step| !step.requires_base()));
            assert_eq!(whole.compared.as_deref(), Some(base));
            let head = "c".repeat(40);
            let tree = "d".repeat(40);
            let body = json!({"repo":"demo","unit":"repository","purpose":"gate",
                "head":head,"base":base});
            let mut inputs = json!({"tree":tree,"recipe":7});
            whole.bind_proof(&mut inputs, Some(base), id);
            let fingerprint = Identity::of(
                &body,
                &inputs,
                &build,
                &LaneFacts::default(),
                None,
                &Value::Null,
            )
            .key();
            json!({"v":1,"id":id,"repo":"demo","unit":"repository","purpose":"gate",
                "host":"host-a","platform":"linux","executor":"local","status":"running",
                "started_at":"20261218T163500Z","log_dir":"","steps":[],
                "head":head,"tree":tree,"base_sha":base,"compared":whole.compared,
                "fingerprint":fingerprint,"asked":{"request":{"body":body}}})
        };
        let cancel = Cancel::default();
        let admit = |r: Value| {
            let (h, cancel) = (&h, &cancel);
            async move {
                admit_work(h, &r, r["fingerprint"].as_str().unwrap(), cancel)
                    .await
                    .unwrap()
            }
        };
        let mut first = record("20261218-163500-4c2a19", &old);
        let mut second = record("20261218-163500-4c2a20", &new);
        for producer in [&mut first, &mut second] {
            assert!(admit(producer.clone()).await.is_none());
            producer["status"] = "pass".into();
            let id = producer["id"].as_str().unwrap();
            h.doc_create(&format!("doc.builder.build.{id}"), producer.clone())
                .await
                .unwrap();
        }
        assert_eq!(first["tree"], second["tree"]);
        let follower = record("20261218-163500-4c2a21", &new);
        let (producer, _) = admit(follower).await.unwrap();
        assert_eq!(producer.id.as_str(), second["id"].as_str().unwrap());
        assert_eq!(producer.base_sha.as_deref(), Some(new.as_str()));
        let saved = h
            .doc_get(&format!("doc.builder.build.{}", producer.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.value["compared"], new.as_str());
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
