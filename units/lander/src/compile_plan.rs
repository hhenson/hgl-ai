//! Whether the landed build recipe of a target can compile a gate. The kit's
//! `compile_command` classifies and selects the steps (contracts/README.md, "Compile group
//! gates"). Here it only says whether a landing rule can work. Nothing is built by it.
use crate::{
    git::GitWorkspace,
    plan::{self, CONTRACTS, KIT, REPOSITORY},
    redact::redact,
};
use anyhow::Result;
use hgl_ai_kit::{
    compile_command::{self, Kind, Selected},
    kept_gate::trigger_skip,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The one script of the kit's list that is read here.
const PACK: &str = "pack.sh";

/// The one repository for which the builder makes the built-in checks itself
/// (units/builder/src/unit.rs). Elsewhere it takes them for steps of the recipe.
const HOME: &str = "hgl-ai";

/// Why one target cannot be compiled on one platform. `None`: it can.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Faults {
    /// Ahead of a full gate, whose test programs are kept, with its quick steps.
    pub kept: Option<Fault>,
    /// What the built-in checks need beside that, where they are asked for.
    pub checks: Option<Fault>,
    /// As the whole proof of a group.
    pub group: Option<Fault>,
}

impl Faults {
    /// Each use without a known fault is unknown.
    pub fn unread(mut self, why: &str) -> Self {
        for fault in [&mut self.kept, &mut self.checks, &mut self.group] {
            fault.get_or_insert_with(|| Fault::Unread(why.into()));
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Steps were selected, and none makes test programs.
    NoSuites,
    /// No step here has the name of these built-in checks.
    NoChecks(String),
    Invalid(String),
    /// It is not known.
    Unread(String),
}

/// The first of these faults, but one that is known before one that is not.
fn first(faults: impl IntoIterator<Item = Option<Fault>>) -> Option<Fault> {
    let faults = faults.into_iter().flatten();
    faults.min_by_key(|fault| matches!(fault, Fault::Unread(_)))
}

/// By target and platform. The platform is empty where the target's are not known.
pub(crate) type Plans = BTreeMap<(String, String), Faults>;

/// A file on `main`. `None`: there is none. An error says why it cannot be read.
type Text = Result<Option<String>, String>;

/// The files on `main` that the plan of one target follows from.
struct Files<'a> {
    recipe: &'a Text,
    pack: &'a Text,
    /// Of [REPOSITORY]: a release cut of it goes by the nightly's steps. An error says
    /// why that is not known.
    release: Result<bool, &'static str>,
}

/// One target on one platform.
#[derive(Clone, Copy)]
struct Target<'a> {
    unit: &'a str,
    platform: &'a str,
    /// The builder makes the built-in checks itself.
    home: bool,
}

/// A step that runs here for the trigger.
struct Step<'a> {
    name: &'a str,
    command: &'a str,
    cwd: &'a str,
    mark: Option<Kind>,
    cargo: bool,
    needs: Vec<String>,
}

fn list<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value[key].as_array().into_iter().flatten()
}

/// The kind and the name of a need. A bare name is a step.
fn need(text: &str) -> Option<(&str, &str)> {
    let (kind, name) = text.split_once(':').unwrap_or(("step", text));
    let known = ["sdk", "tool", "step", "source", "git", "resource"].contains(&kind);
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.+-".contains(c);
    let fits = |c: char| plain(c) || (kind == "resource" && c == '/');
    (known && !name.is_empty() && name.chars().all(fits)).then_some((kind, name))
}

/// What the builder asks of a whole recipe before it selects from it, whatever the
/// platform of a step: known roles, and needs that are declared or stand before it.
fn validate(recipe: &Value) -> Result<(), String> {
    let declared = |key: &str, name: &str| list(recipe, key).any(|row| row["name"] == name);
    let mut seen = BTreeSet::new();
    for step in recipe["step"].as_array().ok_or("the recipe has no steps")? {
        let name = step["name"].as_str().ok_or("a step has no name")?;
        let mark = step.get("compile");
        if mark.is_some_and(|mark| mark.as_str().and_then(Kind::parse).is_none()) {
            return Err(format!("step {name} has an unknown compile role"));
        }
        if step.get("needs").is_some_and(|needs| !needs.is_array()) {
            return Err(format!("step {name} has unreadable needs"));
        }
        let mut resources = BTreeSet::new();
        for text in list(step, "needs") {
            let (kind, of) = text
                .as_str()
                .and_then(need)
                .ok_or_else(|| format!("step {name} has an invalid need {text}"))?;
            let why = match kind {
                "step" if !seen.contains(of) => "which is not before it",
                "source" | "git" if !declared(kind, of) => "which is not declared",
                "resource" => {
                    let (of, mode) = of.split_once('/').unwrap_or((of, "plain"));
                    let known = |row: &Value| row["name"] == of && row["mode"] == mode;
                    if list(recipe, "resource").any(known) && resources.insert(of) {
                        continue;
                    }
                    "which is not declared or repeated"
                }
                _ => continue,
            };
            return Err(format!("step {name} needs {kind} {of}, {why}"));
        }
        if !seen.insert(name) {
            return Err(format!("two steps have the name {name}"));
        }
    }
    Ok(())
}

/// The steps of a recipe that run here for the trigger, in its order.
fn running<'a>(recipe: &'a Value, platform: &str, trigger: &str) -> Result<Vec<Step<'a>>, String> {
    let (os, cpu) = plan::host(platform).map_err(|e| e.to_string())?;
    if list(recipe, "resource").any(|row| list(row, "platforms").any(|name| name == os)) {
        return Err("a resource command is not reviewed".into());
    }
    let mut steps = Vec::new();
    for value in list(recipe, "step") {
        let name = value["name"].as_str().unwrap_or_default();
        let Some(command) = plan::command(value, os, cpu) else {
            continue;
        };
        let on = value.get("on").cloned().map(serde_json::from_value);
        let on: Option<Vec<String>> = on
            .transpose()
            .map_err(|_| format!("step {name} has unreadable triggers"))?;
        if trigger_skip(on.as_deref(), trigger).is_some() {
            continue;
        }
        let needs = list(value, "needs").filter_map(Value::as_str);
        steps.push(Step {
            name,
            command,
            cwd: value["cwd"].as_str().unwrap_or("."),
            mark: value["compile"].as_str().and_then(Kind::parse),
            cargo: value["parser"] == "cargo",
            needs: needs.map(String::from).collect(),
        });
    }
    Ok(steps)
}

/// The steps of a compilation by the kit. `quick`: also the quick steps of a kept
/// compilation, with all they need.
fn select(steps: &[Step<'_>], quick: bool, unit: &str) -> Result<Vec<Selected>, Fault> {
    let given = steps.iter().map(|step| compile_command::Step {
        unit,
        name: step.name,
        run: step.command,
        cwd: step.cwd,
        mark: step.mark,
        cargo_parser: step.cargo,
        needs: &step.needs,
    });
    let mut given: Vec<_> = given.collect();
    // The train asks for each of these beside the programs (`RecipePlan::read`). The kit
    // selects what a producer needs, so one more that needs them all brings them in.
    let asked = steps.iter().map(|step| step.name);
    let asked = asked.filter(|name| !matches!(*name, "compile" | "pack"));
    let asked: Vec<_> = asked.map(|name| format!("step:{name}")).collect();
    if quick {
        given.push(compile_command::Step {
            unit,
            name: "",
            run: "cargo build",
            cwd: ".",
            mark: None,
            cargo_parser: false,
            needs: &asked,
        });
    }
    let mut selected =
        compile_command::select(&given).map_err(|why| Fault::Invalid(why.to_string()))?;
    selected.retain(|one| one.index < steps.len());
    Ok(selected)
}

/// What is wrong with the script that one of the selected steps runs.
fn check_script(steps: &[Step<'_>], selected: &[Selected], pack: &Text) -> Result<(), Fault> {
    let invalid = |why: &str| Err(Fault::Invalid(why.into()));
    let mut scripts = selected
        .iter()
        .filter_map(|one| Some((&steps[one.index], one.command.script.as_ref()?)));
    let Some((step, script)) = scripts.next() else {
        return Ok(());
    };
    if scripts.next().is_some() {
        return invalid("two steps run a reviewed script");
    }
    if script.path() != PACK {
        let why = format!("{} is not read by this lander", script.path());
        return Err(Fault::Unread(why));
    }
    let text = match pack {
        Ok(Some(text)) => text,
        Ok(None) => return invalid("pack.sh is missing"),
        Err(why) => return Err(Fault::Unread(format!("pack.sh: {why}"))),
    };
    script
        .check(text.as_bytes())
        .map_err(|why| Fault::Invalid(why.to_string()))?;
    check_archive(step.name, text).map_err(|why| Fault::Invalid(why.into()))
}

/// The release takes the archive of a `pack.sh` from the directory of the step `compile`.
fn check_archive(step: &str, pack: &str) -> Result<(), &'static str> {
    if pack.contains("-tests.tar") && step != "compile" {
        return Err("the step of an archiving pack.sh is not named compile");
    }
    Ok(())
}

fn faults(files: &Files<'_>, target: Target<'_>) -> Faults {
    let both = |why: &str| Faults {
        kept: Some(Fault::Invalid(why.into())),
        group: Some(Fault::Invalid(why.into())),
        ..Faults::default()
    };
    let recipe = match files.recipe {
        Ok(Some(recipe)) => recipe,
        Ok(None) => return both("recipe.toml is missing"),
        Err(why) => return Faults::default().unread(&format!("recipe.toml: {why}")),
    };
    let Ok(recipe) = toml::from_str::<Value>(recipe) else {
        return both("recipe.toml cannot be read");
    };
    if let Err(why) = validate(&recipe) {
        return both(&why);
    }
    let triggers: &[&str] = match files.release {
        Ok(true) => &["pull-request", "nightly"],
        _ => &["pull-request"],
    };
    let mut found = Faults::default();
    for trigger in triggers {
        let steps = running(&recipe, target.platform, trigger);
        let steps = match steps {
            Ok(steps) => steps,
            Err(why) => return both(&why),
        };
        // The builder takes an unmarked command's programs from Cargo's messages alone.
        let programs = |one: &Selected| {
            let step = &steps[one.index];
            one.command.kind == Kind::Suites && (step.mark.is_some() || step.cargo)
        };
        let kept = match select(&steps, true, target.unit) {
            Err(why) => Some(why),
            Ok(selected) => {
                let script = check_script(&steps, &selected, files.pack).err();
                let suites = selected.iter().any(programs);
                first([script, (!suites).then_some(Fault::NoSuites)])
            }
        };
        let group = select(&steps, false, target.unit)
            .and_then(|selected| check_script(&steps, &selected, files.pack));
        found.kept = first([found.kept, kept]);
        found.checks = found.checks.or_else(|| no_checks(&steps, target));
        found.group = first([found.group, group.err()]);
    }
    match files.release {
        Ok(_) => found,
        Err(why) => found.unread(why),
    }
}

/// A step of the recipe with such a name is a quick step like any other.
fn no_checks(steps: &[Step<'_>], target: Target<'_>) -> Option<Fault> {
    let is_step = |name: &&str| steps.iter().any(|step| step.name == *name);
    let missing = plan::BUILT_IN_CHECKS.iter().copied();
    let missing: Vec<_> = missing.filter(|name| !is_step(name)).collect();
    (!target.home && !missing.is_empty()).then(|| Fault::NoChecks(missing.join(", ")))
}

/// Where the builder takes a target's `pack.sh` from, also where its recipe is a reviewed
/// one. The kit's package is that of the contracts.
fn pack_path(unit: &str) -> String {
    match unit {
        REPOSITORY => PACK.into(),
        KIT | CONTRACTS => format!("{KIT}/{PACK}"),
        unit => format!("units/{unit}/{PACK}"),
    }
}

/// What stands in the way of each target on each of its platforms, by the recipes of
/// `main`. An error says that they could not be read, and nothing of what they hold.
pub(crate) async fn read(
    ws: &GitWorkspace,
    main: &str,
    repo: &str,
    targets: &[(String, Vec<String>)],
) -> Result<Plans> {
    let units = ws.unit_manifests(main, "units/ on main", &[]).await?;
    let mut names = Vec::new();
    for (unit, _) in targets {
        let dir = plan::recipe_dir(repo, unit, units.contains_key(unit));
        names.push(format!("{main}:{dir}recipe.toml"));
        names.push(format!("{main}:{}", pack_path(unit)));
    }
    let texts = texts(ws, &names).await;
    let mut found = Plans::new();
    for ((unit, platforms), [recipe, pack]) in targets.iter().zip(texts.as_chunks::<2>().0) {
        let release = if unit == REPOSITORY {
            let tests = ws.texts(&[format!("{main}:tests.toml")]).await;
            tests.map_or(Err("tests.toml cannot be read"), |texts| {
                has_release(texts.first().and_then(Option::as_deref))
            })
        } else {
            Ok(false)
        };
        let files = Files {
            recipe,
            pack,
            release,
        };
        for platform in platforms {
            let target = Target {
                unit,
                platform,
                home: repo == HOME,
            };
            let key = (unit.clone(), platform.clone());
            found.insert(key, faults(&files, target));
        }
    }
    Ok(found)
}

/// The text of each of these files, so that one that cannot be read spoils no other.
async fn texts(ws: &GitWorkspace, names: &[String]) -> Vec<Text> {
    if let Ok(texts) = ws.texts(names).await {
        return texts.into_iter().map(Ok).collect();
    }
    let mut texts = Vec::new();
    for name in names {
        let text = ws.texts(std::slice::from_ref(name)).await;
        let text = text.map(|mut text| text.pop().flatten());
        texts.push(text.map_err(|e| redact(&format!("{e:#}"))));
    }
    texts
}

/// Whether the root `tests.toml` plans release cuts.
fn has_release(tests: Option<&str>) -> Result<bool, &'static str> {
    let Some(tests) = tests else {
        return Ok(false);
    };
    let tests: Value = toml::from_str(tests).map_err(|_| "tests.toml cannot be read")?;
    Ok(tests.get("release").is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: &str = "linux-x86_64";

    fn target(unit: &str) -> Target<'_> {
        Target {
            unit,
            platform: LINUX,
            home: false,
        }
    }

    fn text(text: &str) -> Text {
        Ok(Some(text.into()))
    }

    fn files<'a>(recipe: &'a Text, pack: &'a Text) -> Files<'a> {
        Files {
            recipe,
            pack,
            release: Ok(false),
        }
    }

    /// Without the built-in checks, which have a test of their own.
    fn with(recipe: &str, pack: &Text, unit: &str) -> Faults {
        let found = faults(&files(&text(recipe), pack), target(unit));
        Faults {
            checks: None,
            ..found
        }
    }

    fn of(recipe: &str) -> Faults {
        with(recipe, &Ok(None), REPOSITORY)
    }

    fn invalid(why: &str) -> Option<Fault> {
        Some(Fault::Invalid(why.into()))
    }

    #[test]
    fn only_a_kept_compile_needs_test_programs() {
        let build = "[[step]]\nname='generate'\nrun='sh generate.sh'\ncompile='build'\n\
                     [[step]]\nname='build'\nrun='sh build.sh'\ncompile='build'\nneeds=['generate']\n";
        let found = of(build);
        assert_eq!(found.kept, Some(Fault::NoSuites));
        assert_eq!(found.group, None);
        let suites = build.replacen("compile='build'\nneeds", "compile='suites'\nneeds", 1);
        assert_eq!(of(&suites), Faults::default());
        let plain = "[[step]]\nname='x'\nrun='cargo test --no-run --message-format=json'\n";
        assert_eq!(of(plain).kept, Some(Fault::NoSuites));
        assert_eq!(of(&format!("{plain}parser='cargo'\n")), Faults::default());
    }

    #[test]
    fn a_recipe_that_the_builder_refuses_serves_neither() {
        let good = "[[step]]\nname='build'\nrun='cargo build'\n";
        for (recipe, why) in [
            ("[", "recipe.toml cannot be read"),
            ("repo='demo'\n", "the recipe has no steps"),
            (
                "[[step]]\nname='build'\nrun='sh build.sh'\n",
                "unknown compile step build: recipe step lacks compile",
            ),
            (
                "[[step]]\nname='suite'\nrun='cargo test'\nparser='cargo'\n",
                "compile step suite runs tests",
            ),
            (
                &format!("{good}needs=['step:make']\n"),
                "step build needs step make, which is not before it",
            ),
            (
                &format!("[[step]]\nname='make'\nrun='sh make.sh'\n{good}needs=['make']\n"),
                "unknown compile step make: recipe step lacks compile",
            ),
            (
                &format!(
                    "[[step]]\nname='make'\nrun='make'\nplatforms=['macos']\n{good}needs=['make']\n"
                ),
                "compile step build needs make, which is no earlier step of this gate",
            ),
            (
                &format!("{good}needs=['build']\n"),
                "step build needs step build, which is not before it",
            ),
            (
                &format!("{good}needs=['source:zlib']\n"),
                "step build needs source zlib, which is not declared",
            ),
            (
                &format!("{good}needs=['git:kit']\n[[source]]\nname='kit'\n"),
                "step build needs git kit, which is not declared",
            ),
            (
                &format!("{good}needs=['resource:sdk/fast']\n"),
                "step build needs resource sdk/fast, which is not declared or repeated",
            ),
            (
                &format!("{good}needs=['lib:zlib']\n"),
                "step build has an invalid need \"lib:zlib\"",
            ),
            (&format!("{good}{good}"), "two steps have the name build"),
            (
                &format!("{good}compile='later'\n"),
                "step build has an unknown compile role",
            ),
            (
                &format!("{good}[[resource]]\nplatforms=['linux']\n"),
                "a resource command is not reviewed",
            ),
        ] {
            let found = of(recipe);
            assert_eq!(found.kept, invalid(why), "{recipe}");
            assert_eq!(found.group, invalid(why), "{recipe}");
        }
        let none = of("[[step]]\nname='fmt'\nrun='cargo fmt --check'\n");
        assert_eq!(none.group, invalid("no compile producer"));
        assert_eq!(none.kept, Some(Fault::NoSuites));
    }

    #[test]
    fn steps_of_other_platforms_and_triggers_do_not_count() {
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        for (more, runs) in [
            ("on=['pull-request']\n", true),
            ("on=['train']\n", true),
            ("on=['main']\n", false),
            ("platforms=['macos']\n", false),
            ("arch=['aarch64']\n", false),
        ] {
            let found = of(&format!("{suites}{more}"));
            assert_eq!(found == Faults::default(), runs, "{more}");
        }
        // A release cut goes by the nightly's steps, so those have to do as well.
        let recipe = text(&format!("{suites}on=['pull-request']\n"));
        let mut files = files(&recipe, &Ok(None));
        files.release = Ok(true);
        let found = faults(&files, target(REPOSITORY));
        assert_eq!(found.kept, Some(Fault::NoSuites));
    }

    #[test]
    fn a_step_that_runs_tests_serves_neither_whatever_its_role() {
        let tests = "[[step]]\nname='all'\nrun='cargo test'\n";
        let why = invalid("compile step all runs tests");
        for recipe in [
            format!("{tests}compile='build'\n"),
            format!("{tests}compile='suites'\n"),
            format!(
                "{tests}compile='check'\n\
                 [[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\nneeds=['all']\n"
            ),
        ] {
            let found = of(&recipe);
            assert_eq!((&found.kept, &found.group), (&why, &why), "{recipe}");
        }
    }

    #[test]
    fn quick_steps_count_only_where_the_programs_are_kept() {
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        let lint = format!("{suites}[[step]]\nname='lint'\nrun='sh lint.sh'\n");
        let found = of(&lint);
        assert_eq!(
            found.kept,
            invalid("unknown compile step lint: recipe step lacks compile")
        );
        assert_eq!(found.group, None);
        assert_eq!(of(&format!("{lint}compile='check'\n")), Faults::default());
        assert_eq!(of(&format!("{lint}on=['nightly']\n")), Faults::default());
        let needs = format!(
            "[[step]]\nname='set-up'\nrun='sh a.sh'\non=['nightly']\n\
             {lint}compile='check'\nneeds=['set-up']\n"
        );
        let why = invalid("compile step lint needs set-up, which is no earlier step of this gate");
        assert_eq!(of(&needs).kept, why);
    }

    #[test]
    fn a_marked_guard_is_a_quick_step() {
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        let guard = "[[step]]\nname='layers'\nrun='\"$HGL_AI_CHECKS\" layers --root .'\n";
        let marked = of(&format!("{suites}{guard}compile='check'\n"));
        assert_eq!(marked, Faults::default());
        let why = invalid("unknown compile step layers: recipe step lacks compile");
        assert_eq!(of(&format!("{suites}{guard}")).kept, why);
    }

    #[test]
    fn an_unreadable_release_plan_hides_no_fault_of_the_recipe() {
        assert_eq!(has_release(None), Ok(false));
        assert_eq!(has_release(Some("[release]\n")), Ok(true));
        let recipe = text("[[step]]\nname='build'\nrun='cargo build'\n");
        let mut files = files(&recipe, &Ok(None));
        files.release = has_release(Some("["));
        let found = faults(&files, target(REPOSITORY));
        assert_eq!(found.kept, Some(Fault::NoSuites));
        let why = Fault::Unread("tests.toml cannot be read".into());
        assert_eq!(found.group, Some(why));
    }

    #[test]
    fn a_pack_script_counts_only_as_it_was_reviewed() {
        let recipe = "[[step]]\nname='compile'\nrun='sh pack.sh'\nparser='cargo'\n";
        let of = |recipe: &str, pack: Option<&str>, unit| {
            with(recipe, &Ok(pack.map(String::from)), unit).group
        };
        let script = include_str!("../pack.sh");
        let own = Some(script);
        assert_eq!(of(recipe, own, "lander"), None);
        assert_eq!(of(&format!("{recipe}cwd='.'\n"), own, "lander"), None);
        let why = invalid("compile step compile runs its script outside the unit's directory");
        assert_eq!(of(&format!("{recipe}cwd='sub'\n"), own, "lander"), why);
        let why = invalid("unreviewed compile script pack.sh of lander");
        assert_eq!(of(recipe, Some("cargo test"), "lander"), why);
        let why = invalid("pack.sh is missing");
        assert_eq!(of(recipe, None, "lander"), why);
        // An archive goes where the release looks for it only from this step.
        let archive = "tar -cf \"$out/demo-tests.tar\"";
        assert!(check_archive("compile", archive).is_ok());
        assert!(check_archive("build", archive).is_err());
        assert!(check_archive("build", script).is_ok());
        for (unit, path) in [
            (REPOSITORY, "pack.sh"),
            (KIT, "kit/pack.sh"),
            (CONTRACTS, "kit/pack.sh"),
            ("slack", "units/slack/pack.sh"),
        ] {
            assert_eq!(pack_path(unit), path);
        }
    }

    #[test]
    fn the_landed_recipe_of_this_unit_can_compile_ahead() {
        let recipe = include_str!("../recipe.toml");
        let pack = text(include_str!("../pack.sh"));
        assert_eq!(with(recipe, &pack, "lander"), Faults::default());
    }

    #[test]
    fn an_unreadable_file_hides_no_fault_that_does_not_need_it() {
        let unread = |why: &str| Some(Fault::Unread(why.into()));
        let away: Text = Err("too large".into());
        let found = faults(&files(&away, &away), target("demo"));
        let why = unread("recipe.toml: too large");
        let all = [&found.kept, &found.checks, &found.group];
        assert_eq!(all, [&why; 3]);
        // Nothing runs the script here.
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        assert_eq!(with(suites, &away, "demo"), Faults::default());
        let pack = "[[step]]\nname='compile'\nrun='sh pack.sh'\n";
        let why = unread("pack.sh: too large");
        let found = with(&format!("{pack}parser='cargo'\n"), &away, "demo");
        assert_eq!((&found.kept, &found.group), (&why, &why));
        let found = with(&format!("{pack}compile='build'\n"), &away, "demo");
        assert_eq!((found.kept, found.group), (Some(Fault::NoSuites), why));
    }

    #[test]
    fn the_built_in_checks_need_steps_where_the_builder_makes_none() {
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        let checks = |recipe: &str, home| {
            let target = Target {
                home,
                ..target(REPOSITORY)
            };
            let found = faults(&files(&text(recipe), &Ok(None)), target);
            assert_eq!((found.kept, found.group), (None, None));
            found.checks
        };
        let all = plan::BUILT_IN_CHECKS.join(", ");
        assert_eq!(checks(suites, false), Some(Fault::NoChecks(all)));
        assert_eq!(checks(suites, true), None);
        let mut recipe = suites.to_owned();
        for name in plan::BUILT_IN_CHECKS {
            recipe += &format!("[[step]]\nname='{name}'\nrun='sh {name}.sh'\ncompile='check'\n");
        }
        assert_eq!(checks(&recipe, false), None);
        // The last of them does not run for a gate.
        let one = Some(Fault::NoChecks("checks-literals".into()));
        assert_eq!(checks(&format!("{recipe}on=['nightly']\n"), false), one);
    }
}
