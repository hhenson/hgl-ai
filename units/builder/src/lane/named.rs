//! The build steps that the `iterate` build of a role names, and those that make what its
//! named tests read (hgl-ai#7846). Both run whatever their `on` where that has `main`. A
//! Ready, a gate and the operator's own steps are never chosen here.
use crate::{
    build::{Platform, Trigger},
    client::selection::Purpose,
    recipe::{CompileKind, Need, ParserKind, Recipe, RecipeError, Step, StepTrigger, wildcard},
    request,
};
use serde_json::Value;
use std::collections::BTreeSet;

/// What a request names.
#[derive(Debug, Clone)]
pub(crate) struct Named {
    /// Build steps, of a `manual` request. Those of any other one keep to their `on`.
    steps: Vec<String>,
    /// Steps of `tests.toml`.
    tests: Vec<String>,
    trigger: Trigger,
}

/// What a test step reads.
#[derive(Debug, PartialEq, Eq)]
enum Read {
    /// `artifacts/STEP/FILE`. The file is empty where the directory itself is named.
    /// `run`: the command names it, so the step cannot run without it.
    File {
        step: String,
        file: String,
        run: bool,
    },
    /// A program of the pack, such as `tests/unit`.
    Program(String),
}

fn invalid<T>(why: String) -> Result<T, RecipeError> {
    Err(RecipeError::Invalid(why))
}

/// Runs for a change, or for main.
fn allowed(step: &Step) -> bool {
    step.on.as_ref().is_none_or(|on| {
        on.iter()
            .any(|t| matches!(t, StepTrigger::Main | StepTrigger::PullRequest))
    })
}

fn triggers(step: &Step) -> String {
    let on = step.on.iter().flatten();
    let names = on.filter_map(|t| Some(serde_json::to_value(t).ok()?.as_str()?.to_owned()));
    names.collect::<Vec<_>>().join(", ")
}

/// The paths below `artifacts/` that `text` names, without that directory.
fn artifacts(text: &str) -> impl Iterator<Item = &str> {
    const DIR: &str = "artifacts/";
    text.match_indices(DIR).filter_map(|(at, _)| {
        let before = &text[..at];
        // `../artifacts/a` is one, `my-artifacts/a` and `out/artifacts/a` are not.
        let inside = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        let starts = match before.strip_suffix('/') {
            Some(parent) => parent.ends_with('.'),
            None => !before.ends_with(inside),
        };
        let rest = &text[at + DIR.len()..];
        let end = rest.find(|c: char| c.is_whitespace() || "'\"`:;,|&()<>".contains(c));
        let path = rest[..end.unwrap_or(rest.len())].trim_end_matches('/');
        (starts && !path.is_empty()).then_some(path)
    })
}

fn reads(test: &Step, platform: Platform) -> Vec<Read> {
    let run = test.run_for(platform).unwrap_or_default();
    let others = test.env.values().map(String::as_str).chain([&*test.cwd]);
    let texts = [(run, true)]
        .into_iter()
        .chain(others.map(|text| (text, false)));
    let mut found = Vec::new();
    for (text, run) in texts {
        for path in artifacts(text) {
            let (step, file) = path.split_once('/').unwrap_or((path, ""));
            // `@resource` is the tester's to fetch, and `STEP@first` is a former attempt.
            if !step.contains('@') {
                found.push(Read::File {
                    step: step.into(),
                    file: file.into(),
                    run,
                });
            }
        }
    }
    // After `tar` or `cd` a program is one of the archive or of that directory.
    let parts: Vec<Vec<&str>> = run
        .split("&&")
        .map(|part| part.split_whitespace().collect())
        .collect();
    if !parts
        .iter()
        .any(|part| matches!(part.first(), Some(&("tar" | "cd"))))
    {
        let programs = parts.iter().filter_map(|part| part.first());
        let programs = programs.map(|p| p.trim_matches(['\'', '"']).trim_start_matches("./"));
        let packed = programs.filter(|p| p.starts_with("tests/") || p.starts_with("bin/"));
        found.extend(packed.map(|p| Read::Program(p.into())));
    }
    found
}

/// Whether `artifacts` of `step` can name `file`. A variable in the name is not known here.
fn makes(step: &Step, file: &str) -> bool {
    file.is_empty()
        || step.artifacts.iter().any(|path| {
            let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
            name.contains('$') || wildcard(name, file)
        })
}

/// Whether the programs of `step` can be in the pack.
fn packs(step: &Step, platform: Platform) -> bool {
    step.name == "pack"
        || step.parser == ParserKind::Cargo
            && super::compile::compile_kind(step, platform) != Some(CompileKind::Check)
}

impl Named {
    /// `None`: `on` and the steps of the request alone decide.
    pub(crate) fn of(b: &Value, sender: Option<&str>) -> Option<Self> {
        if b["purpose"] != "iterate" || !sender?.starts_with("bridge.") {
            return None;
        }
        let names = |list: &Value| -> Vec<String> {
            let names = list.as_array().into_iter().flatten();
            names.filter_map(|n| n.as_str().map(String::from)).collect()
        };
        let trigger = request::trigger(b);
        let steps = match trigger {
            Trigger::Manual => names(&b["steps"]),
            _ => Vec::new(),
        };
        let tests = names(&b["test"]["steps"]);
        (!steps.is_empty() || !tests.is_empty()).then_some(Self {
            steps,
            tests,
            trigger,
        })
    }

    pub(crate) fn has_tests(&self) -> bool {
        !self.tests.is_empty()
    }

    pub(crate) fn has_steps(&self) -> bool {
        !self.steps.is_empty()
    }

    /// Take the `on` from each step that has to run although the trigger leaves it out, and
    /// add to `only` what is missing there. Returns the names of both, in the recipe's order.
    /// `tests`: the `tests.toml` of the commit, where it can be read. `tracked`: whether a
    /// path of the unit is a file of the commit, which the pack has without a step.
    pub(crate) fn select(
        &self,
        recipe: &mut Recipe,
        only: &mut Option<Vec<String>>,
        tests: Option<&Recipe>,
        (platform, arch): (Platform, Option<&str>),
        tracked: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<String>, RecipeError> {
        let left_out = |step: &Step| {
            self.trigger != Trigger::Manual
                && step
                    .trigger_skip_for(&self.trigger, Purpose::Other)
                    .is_some()
        };
        let here = |step: &&Step| step.applies(platform) && step.on_arch(arch);
        let steps: Vec<&Step> = recipe.steps.iter().filter(here).collect();
        let find = |name: &str| steps.iter().copied().find(|step| step.name == name);
        let asked = |step: &Step| only.as_ref().is_none_or(|only| only.contains(&step.name));

        // Each with the words for a refusal. The recipe's own plan refuses an unknown name.
        let mut due: Vec<(&Step, String)> = self
            .steps
            .iter()
            .filter_map(|name| Some((find(name)?, format!("step {name}"))))
            .collect();
        let named = |step: &&Step| self.tests.contains(&step.name);
        for test in tests.iter().flat_map(|t| &t.steps).filter(named) {
            if !here(&test) {
                continue;
            }
            for read in reads(test, platform) {
                match read {
                    Read::File { step, file, run } => {
                        let path = format!("artifacts/{step}/{file}");
                        let reader = format!("the test step {} reads {path}", test.name);
                        match find(&step) {
                            Some(maker) if makes(maker, &file) => {
                                let why = format!(
                                    "step {step}, which makes {path} for the test step {},",
                                    test.name
                                );
                                due.push((maker, why));
                            }
                            // The builder packs by itself, whatever the recipe has.
                            _ if step == "pack" || !run => {}
                            Some(_) => {
                                return invalid(format!(
                                    "{reader}, and `artifacts` of step {step} in recipe.toml \
                                     does not name that file, so no step is known to make it"
                                ));
                            }
                            None => {
                                return invalid(format!(
                                    "{reader}, and recipe.toml has no step {step} on {platform}, \
                                     so no step is known to make it"
                                ));
                            }
                        }
                    }
                    Read::Program(program) => {
                        let all = steps.iter().copied();
                        let makers: Vec<&Step> = all.filter(|s| packs(s, platform)).collect();
                        // Cargo names its programs only once it has built them. Where one of
                        // these steps runs anyway, the program is taken to be from there.
                        let runs = |s: &&Step| {
                            asked(s) && !left_out(s) || due.iter().any(|(d, _)| d.name == s.name)
                        };
                        if makers.is_empty() || makers.iter().any(runs) || tracked(&program) {
                            continue;
                        }
                        let names: Vec<_> = makers.iter().map(|s| s.name.as_str()).collect();
                        let [maker] = makers[..] else {
                            return invalid(format!(
                                "the test step {} runs {program}, and the recipe does not say \
                                 which step makes it: one of {}. Name that step too",
                                test.name,
                                names.join(", ")
                            ));
                        };
                        let why = format!(
                            "step {}, which makes {program} for the test step {},",
                            maker.name, test.name
                        );
                        due.push((maker, why));
                    }
                }
            }
        }

        // A step is skipped where one that it needs is, so these run too.
        let mut chosen = BTreeSet::new();
        while let Some((step, why)) = due.pop() {
            if !allowed(step) {
                return invalid(format!(
                    "{why} does not run on main (`on` is {}), so no author can ask for it",
                    triggers(step)
                ));
            }
            if !chosen.insert(step.name.clone()) {
                continue;
            }
            for need in step.needs() {
                if let Need::Step(name) = need
                    && let Some(needed) = find(&name)
                {
                    let why = format!("step {name}, which step {} needs,", step.name);
                    due.push((needed, why));
                }
            }
        }
        let added: Vec<String> = steps
            .iter()
            .filter(|s| chosen.contains(&s.name) && (left_out(s) || !asked(s)))
            .map(|s| s.name.clone())
            .collect();
        for step in &mut recipe.steps {
            if added.contains(&step.name) {
                step.on = None;
            }
        }
        if let Some(only) = only {
            let missing = added.iter().filter(|name| !only.contains(name));
            let missing: Vec<_> = missing.cloned().collect();
            only.extend(missing);
        }
        Ok(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BUILD: &str = r#"
repo = "demo"
[[step]]
name = "fmt"
run = "true"
[[step]]
name = "generate"
run = "true"
on = ["main"]
[[step]]
name = "test-programs"
run = "true"
on = ["main", "nightly"]
needs = ["step:fmt", "step:generate", "tool:tar"]
artifacts = ["$HGL_AI_BUILD_DIR/test-programs.tar.gz", "$HGL_AI_BUILD_DIR/*.json"]
[[step]]
name = "cargo-tests"
run = "cargo test --locked"
parser = "cargo"
on = ["main"]
[[step]]
name = "bench"
run = "true"
on = ["nightly", "release"]
artifacts = ["bench.txt"]
[[step]]
name = "mac"
run = "true"
platforms = ["macos"]
artifacts = ["mac.txt"]
"#;

    /// Steps of `tests.toml` with these commands, named `t0`, `t1`, …
    fn tests(runs: &[&str]) -> Recipe {
        let steps = runs.iter().enumerate();
        let steps = steps.map(|(n, run)| format!("[[step]]\nname = 't{n}'\nrun = \"{run}\"\n"));
        Recipe::test_plan(&format!("repo = 'demo'\n{}", steps.collect::<String>())).unwrap()
    }

    fn manual(steps: &[&str]) -> Value {
        json!({"purpose":"iterate","steps":steps,"worktree_trigger":"manual"})
    }

    fn tested(names: &[&str]) -> Value {
        json!({"purpose":"iterate","test":{"steps":names,"times":1}})
    }

    /// The added steps, those of the request then, and the recipe.
    type Chosen = (Vec<String>, Option<Vec<String>>, Recipe);

    fn choose_in(build: &str, b: &Value, tests: Option<&Recipe>) -> Result<Chosen, String> {
        let mut recipe = Recipe::parse(build).unwrap();
        let mut only = serde_json::from_value(b["steps"].clone()).unwrap();
        let named = Named::of(b, Some("bridge.host-a")).unwrap();
        let on = (Platform::Linux, Some("x86_64"));
        let tracked = |path: &str| path == "tests/script";
        let added = named.select(&mut recipe, &mut only, tests, on, &tracked);
        added
            .map(|added| (added, only, recipe))
            .map_err(|e| e.to_string())
    }

    fn choose(b: &Value, tests: Option<&Recipe>) -> Result<Chosen, String> {
        choose_in(BUILD, b, tests)
    }

    const UNPACK: &str = "tar -xf artifacts/test-programs/test-programs.tar.gz && tests/unit";

    #[test]
    fn a_named_test_brings_the_step_that_makes_its_file_and_what_that_needs() {
        let (added, only, recipe) = choose(&tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap();
        // `fmt` runs for a change anyway.
        assert_eq!(added, ["generate", "test-programs"]);
        assert_eq!(only, None);
        let trigger = request::trigger(&tested(&["t0"]));
        let runs = |step: &&Step| step.trigger_skip(&trigger).is_none();
        let runs: Vec<_> = recipe.steps.iter().filter(runs).map(|s| &s.name).collect();
        assert_eq!(runs, ["fmt", "generate", "test-programs", "mac"]);

        // A list of steps without `manual` keeps to `on`, but for what the test reads.
        let mut b = tested(&["t0"]);
        b["steps"] = json!(["fmt", "cargo-tests"]);
        let (added, only, recipe) = choose(&b, Some(&tests(&[UNPACK]))).unwrap();
        assert_eq!(added, ["generate", "test-programs"]);
        let all = ["fmt", "cargo-tests", "generate", "test-programs"];
        assert_eq!(only.unwrap(), all);
        let cargo = recipe.steps.iter().find(|s| s.name == "cargo-tests");
        assert!(cargo.unwrap().on.is_some());
    }

    #[test]
    fn only_the_named_tests_count_and_a_test_without_such_a_file_changes_nothing() {
        let tests = tests(&["tests/script", UNPACK]);
        let b = tested(&["t0"]);
        let (added, only, recipe) = choose(&b, Some(&tests)).unwrap();
        assert!(added.is_empty() && only.is_none());
        assert_eq!(recipe, Recipe::parse(BUILD).unwrap());
        // The tester says what is wrong with a name or a file that is not there.
        assert!(
            choose(&tested(&["none"]), Some(&tests))
                .unwrap()
                .0
                .is_empty()
        );
        assert!(choose(&b, None).unwrap().0.is_empty());
    }

    #[test]
    fn a_step_named_by_its_author_runs_with_what_it_needs_where_main_runs_it() {
        let (added, only, _) = choose(&manual(&["test-programs"]), None).unwrap();
        assert_eq!(added, ["fmt", "generate"]);
        assert_eq!(only.unwrap(), ["test-programs", "fmt", "generate"]);
        let (added, only, _) = choose(&manual(&["cargo-tests"]), None).unwrap();
        assert!(added.is_empty());
        assert_eq!(only.unwrap(), ["cargo-tests"]);
        let why = choose(&manual(&["fmt", "bench"]), None).unwrap_err();
        assert_eq!(
            why,
            "recipe: step bench does not run on main (`on` is nightly, release), so no author \
             can ask for it"
        );
    }

    #[test]
    fn a_refusal_names_the_file_and_the_step() {
        for (run, parts) in [
            (
                "tar -xf artifacts/test-programs/other.tar && tests/unit",
                &["t0", "artifacts/test-programs/other.tar", "does not name"][..],
            ),
            (
                "tar -xf artifacts/gone/a.tar && tests/unit",
                &["t0", "artifacts/gone/a.tar", "no step gone on linux"],
            ),
            (
                "tests/unit artifacts/mac/mac.txt",
                &["t0", "artifacts/mac/mac.txt", "no step mac on linux"],
            ),
            (
                "tests/script artifacts/bench/bench.txt",
                &["t0", "artifacts/bench/bench.txt", "step bench", "nightly"],
            ),
        ] {
            let why = choose(&tested(&["t0"]), Some(&tests(&[run]))).unwrap_err();
            assert!(parts.iter().all(|part| why.contains(part)), "{why}");
        }
        let needs = BUILD
            .replace("\"step:generate\", ", "\"step:late\", ")
            .replace(
                "[[step]]\nname = \"test-programs\"",
                "[[step]]\nname = \"late\"\nrun = \"true\"\non = [\"release\"]\n\
             [[step]]\nname = \"test-programs\"",
            );
        let why = choose_in(&needs, &tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap_err();
        assert!(
            why.contains("step late, which step test-programs needs,"),
            "{why}"
        );
    }

    #[test]
    fn a_packed_program_comes_from_the_one_cargo_step_or_from_one_that_runs() {
        let b = tested(&["t0"]);
        let unit = tests(&["tests/unit --quiet"]);
        assert_eq!(choose(&b, Some(&unit)).unwrap().0, ["cargo-tests"]);

        let more = "[[step]]\nname = \"more\"\nparser = \"cargo\"\n";
        let second = format!("{BUILD}{more}run = \"sh more.sh\"\non = [\"main\"]\n");
        let why = choose_in(&second, &b, Some(&unit)).unwrap_err();
        for part in ["t0", "tests/unit", "cargo-tests, more"] {
            assert!(why.contains(part), "{why}");
        }
        // The author can say which.
        let mut which = manual(&["more"]);
        which["test"] = b["test"].clone();
        let (added, only, _) = choose_in(&second, &which, Some(&unit)).unwrap();
        assert!(added.is_empty());
        assert_eq!(only.unwrap(), ["more"]);

        let runs = format!("{BUILD}{more}run = \"sh more.sh\"\n");
        assert!(choose_in(&runs, &b, Some(&unit)).unwrap().0.is_empty());
        // Clippy makes no program.
        let clippy = "cargo clippy --all-targets --locked -- -D warnings";
        let lint = format!("{BUILD}{more}run = \"{clippy}\"\n");
        let (added, ..) = choose_in(&lint, &b, Some(&unit)).unwrap();
        assert_eq!(added, ["cargo-tests"]);
    }

    #[test]
    fn a_path_below_artifacts_is_found_where_it_starts() {
        let found = |text: &'static str| artifacts(text).collect::<Vec<_>>();
        assert_eq!(found("tar -xf artifacts/a/b.tar&& x"), ["a/b.tar"]);
        assert_eq!(
            found("--in='../../artifacts/a/b' artifacts/c/"),
            ["a/b", "c"]
        );
        assert!(found("my-artifacts/a/b out/artifacts/a/b artifacts/").is_empty());

        let mut plan = tests(&["tests/script"]);
        let step = &mut plan.steps[0];
        step.env.insert("A".into(), "artifacts/bench".into());
        step.env
            .insert("B".into(), "artifacts/@resource/x/y.tar".into());
        let read = |step: &str, run| Read::File {
            step: step.into(),
            file: String::new(),
            run,
        };
        let program = Read::Program("tests/script".into());
        assert_eq!(
            reads(step, Platform::Linux),
            [read("bench", false), program]
        );
        // A variable can name a place that the step only writes.
        step.env.insert("A".into(), "artifacts/out/new".into());
        assert!(choose(&tested(&["t0"]), Some(&plan)).unwrap().0.is_empty());
    }

    #[test]
    fn only_a_role_s_iterate_request_chooses_steps() {
        let bridge = Some("bridge.host-a");
        let both = [manual(&["fmt"]), tested(&["t0"])];
        for b in &both {
            assert!(Named::of(b, bridge).is_some());
            assert!(Named::of(b, Some("operator")).is_none());
            assert!(Named::of(b, None).is_none());
            for purpose in ["ready", "gate", "custom", "release", "artifact"] {
                let mut other = b.clone();
                other["purpose"] = purpose.into();
                assert!(Named::of(&other, bridge).is_none(), "{purpose}");
            }
        }
        // `run-build` without names lists each step: those keep to `on`.
        let all = json!({"purpose":"iterate","steps":["fmt","cargo-tests"]});
        assert!(Named::of(&all, bridge).is_none());
    }
}
