//! Select producers from the landed build recipe only. tests.toml is an
//! input to packing, never a source of steps for this build.
use super::*;
use crate::recipe::{CompileKind, RecipeError};
use hgl_ai_kit::compile_command::{self, Kind, Refused, Shell};
use std::collections::BTreeSet;

const UNIT_LINT: &str = "cargo clippy --all-targets --locked -- -D warnings";
const INTEGRATION_LINT: &str =
    "cargo clippy --bins --test 'integration*' --all-features --locked -- -D warnings";

/// Apply after compile selection and pack script verification. The lander checks
/// the exact rows of a kept gate against the landed recipe.
pub(super) fn add_integration_lint(
    recipe: &mut Recipe,
    platform: Platform,
    b: &Value,
) -> Result<Option<crate::Step>> {
    if let Some(step) = recipe.steps.iter_mut().find(|s| {
        s.run_for(platform) == Some(UNIT_LINT)
            && matches!(s.compile, None | Some(CompileKind::Check))
            && s.cwd == "."
            && s.on.is_none()
            && s.target.is_none()
            && s.package.is_none()
    }) {
        step.run = crate::recipe::Run::One(format!("{UNIT_LINT} && {INTEGRATION_LINT}"));
        return Ok(None);
    }
    let mut lint: crate::Step = serde_json::from_value(json!({
        "name": "integration-clippy", "run": INTEGRATION_LINT, "parser": "cargo",
        "needs": ["tool:cargo"], "time": "30m"
    }))?;
    if kept_full(b) {
        // The lint shares the first active row, but runs from the unit root
        // under its own cap before the recipe command starts.
        let trigger = request::trigger(b);
        let step = recipe
            .steps
            .iter()
            .find(|s| !skipped(s, None, &trigger))
            .ok_or_else(|| invalid("no active build step for integration lint"))?;
        lint.name.clone_from(&step.name);
        return Ok(Some(lint));
    }
    ensure!(
        !recipe.steps.iter().any(|s| s.name == lint.name),
        invalid("reserved integration-clippy step name")
    );
    recipe.steps.insert(0, lint);
    Ok(None)
}

/// A step as the kit's compile command list judges it. Only the check of a pinned script
/// needs the unit.
fn judged<'a>(
    step: &'a crate::Step,
    unit: &'a str,
    platform: Platform,
) -> compile_command::Step<'a> {
    compile_command::Step {
        unit,
        name: &step.name,
        run: step.run_for(platform).unwrap_or_default(),
        shell: Shell::for_platform(platform.as_str()),
        cwd: &step.cwd,
        mark: step.compile.and_then(|mark| match mark {
            CompileKind::Check => Some(Kind::Check),
            CompileKind::Build => Some(Kind::Build),
            CompileKind::Suites => Some(Kind::Suites),
            CompileKind::Invalid => None,
        }),
        cargo_parser: step.parser == crate::ParserKind::Cargo,
        needs: &step.needs,
    }
}

fn refused(why: Refused) -> InvalidSteps {
    invalid(why.to_string())
}

pub(super) fn is_check(step: &crate::Step, platform: Platform) -> bool {
    step.compile.map_or_else(
        || matches!(judged(step, "", platform).classify(), Ok(Some(c)) if c.kind == Kind::Check),
        |mark| mark == CompileKind::Check,
    )
}

/// The test programs in the archive `<unit>-tests.tar` of a reviewed pack script. A script
/// that makes no such archive leaves its programs to Cargo's messages.
fn archive_members(unit: &str, script: &str) -> &'static [&'static str] {
    if !script.contains(&format!("{unit}-tests.tar")) {
        return &[];
    }
    match unit {
        "bridge" => &["lib", "contracts"],
        "coordinator" => &["lib", "unit", "contracts"],
        "deploy" => &["unit", "agent", "contracts"],
        "install" => &["unit", "contracts"],
        _ => &[],
    }
}

// Execute the reviewed text itself. A checkout can change pack.sh independently
// of the activated recipe, including between planning and running the step.
pub(super) fn pin_packers(
    lane: &Lane,
    src: &str,
    (unit, package_dir): (&str, &str),
    recipe: &mut Recipe,
    platform: Platform,
    whole: Option<&whole::Whole>,
    b: &Value,
) -> Result<&'static [&'static str]> {
    let mut archived: Option<&'static [&'static str]> = None;
    let trigger = request::trigger(b);
    for step in &mut recipe.steps {
        if !step.applies(platform) || skipped(step, whole, &trigger) {
            continue;
        }
        // Selection has judged each command. What has no script here is not pinned.
        let Ok(Some(compile_command::Command {
            script: Some(script),
            ..
        })) = judged(step, unit, platform).classify()
        else {
            continue;
        };
        ensure!(archived.is_none(), invalid("ambiguous pack scripts"));
        let path = crate::unit::path_in(package_dir, script.path());
        // The list pins the exact bytes, also the last line end. Read the raw Git blob
        // bytes without lossy decoding, require valid UTF-8 for execution, and verify
        // those exact bytes against the kit's pin.
        let bytes = lane.blob_bytes(src, &format!("HEAD:{path}"))?;
        let text = String::from_utf8(bytes).map_err(|_| {
            invalid(format!(
                "compile script {} of {unit} is not UTF-8",
                script.path()
            ))
        })?;
        script.check(text.as_bytes()).map_err(refused)?;
        let members = archive_members(unit, &text);
        if !members.is_empty() {
            // The release recipe unpacks artifacts/compile/<unit>-tests.tar.
            ensure!(
                step.name == "compile",
                invalid("wrong archive output directory")
            );
        }
        archived = Some(members);
        step.run = crate::recipe::Run::One(text.trim_end().into());
    }
    Ok(archived.unwrap_or_default())
}

pub(crate) fn requested(b: &Value, name: &str) -> bool {
    b["compile_only"]["quick_steps"]
        .as_array()
        .is_some_and(|steps| steps.iter().any(|n| n == name))
}

pub(super) fn add_quick_checks(recipe: &mut Recipe, b: &Value, main: &str) -> Result<()> {
    add_checks(recipe, "gate", main)?;
    recipe
        .steps
        .retain(|s| !reserved_check(s) || requested(b, &s.name));
    Ok(())
}

pub(super) fn kept_full(b: &Value) -> bool {
    b["full"] == true && b["compile_only"]["keep"].is_object()
}

pub(crate) fn kept_repository(b: &Value) -> bool {
    b["unit"] == crate::unit::REPOSITORY && kept_full(b)
}

fn skipped(
    step: &crate::Step,
    whole: Option<&whole::Whole>,
    trigger: &crate::build::Trigger,
) -> bool {
    whole.and_then(|w| w.steps.get(&step.name)).map_or_else(
        || step.trigger_skip_for(trigger, "gate".into()).is_some(),
        |plan| plan.is_skipped(),
    )
}

/// Filter placement copies independently. Without a comparison, return
/// the nightly alternative alongside the PR if both plans are possible.
pub(crate) fn select(
    recipe: &mut Recipe,
    b: &Value,
    platform: Platform,
    release_cut: Option<bool>,
    judge: bool,
) -> Result<Option<Recipe>> {
    if !kept_repository(b) {
        select_for(recipe, b, platform, None, judge)?;
        return Ok(None);
    }
    let candidate = |trigger| -> Result<Recipe> {
        let mut copy = recipe.clone();
        select_steps(&mut copy, b, platform, None, &trigger, judge)?;
        // Selection already applied this trigger. Do not filter a nightly
        // step again by the request's PR trigger during SDK placement.
        for step in &mut copy.steps {
            step.on = None;
            step.paths = None;
        }
        Ok(copy)
    };
    let pr = || candidate(request::trigger(b));
    let night = || candidate(crate::build::Trigger::Nightly);
    let (primary, alternate) = match release_cut {
        Some(false) => (pr()?, None),
        Some(true) => (night()?, None),
        None => match (pr(), night()) {
            (Ok(pr), Ok(night)) => (pr, Some(night)),
            (Ok(only), Err(_)) | (Err(_), Ok(only)) => (only, None),
            (Err(error), Err(_)) => return Err(error),
        },
    };
    *recipe = primary;
    Ok(alternate)
}

pub(super) fn select_for(
    recipe: &mut Recipe,
    b: &Value,
    platform: Platform,
    whole: Option<&whole::Whole>,
    judge: bool,
) -> Result<()> {
    select_steps(recipe, b, platform, whole, &request::trigger(b), judge)
}

pub(super) fn invalid(reason: impl Into<String>) -> InvalidSteps {
    InvalidSteps(RecipeError::Invalid(reason.into()))
}

fn select_steps(
    recipe: &mut Recipe,
    b: &Value,
    platform: Platform,
    whole: Option<&whole::Whole>,
    trigger: &crate::build::Trigger,
    judge: bool,
) -> Result<()> {
    ensure!(
        !recipe
            .resources
            .iter()
            .any(|r| r.platforms.contains(&platform)),
        invalid("compile-only resource command has not been reviewed")
    );
    let mut quick: Vec<String> = serde_json::from_value(
        b["compile_only"]
            .get("quick_steps")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )
    .map_err(|e| invalid(e.to_string()))?;
    if judge {
        quick.retain(|name| {
            !generated_checks("gate").any(|check| name.strip_prefix("checks-") == Some(check))
        });
    }
    let skipped = |s: &crate::Step| skipped(s, whole, trigger);
    recipe.plan(platform, Some(&quick)).map_err(InvalidSteps)?;
    let mut names = BTreeSet::new();

    let mut suites = false;
    for s in &recipe.steps {
        if !s.applies(platform) || skipped(s) {
            continue;
        }
        // The list refuses a step that looks like a producer and is none that it knows.
        let command = judged(s, "", platform).classify().map_err(refused)?;
        if let Some(command) = command.filter(|command| command.kind.is_producer()) {
            suites |= command.kind == Kind::Suites
                && (s.compile.is_some() || s.parser == crate::ParserKind::Cargo);
            names.insert(s.name.clone());
        }
    }
    ensure!(suites, invalid("no test executable producer"));
    // The reviewed repository guards run the checks CLI, including the
    // structure guard's base setup. Match the entire command, never a prefix.
    let guards = if kept_repository(b) && judge {
        Some(Recipe::parse(include_str!("../../../../recipe.toml"))?)
    } else {
        None
    };
    names.extend(quick);
    loop {
        let count = names.len();
        for step in &recipe.steps {
            if !names.contains(&step.name) {
                continue;
            }
            ensure!(
                step.applies(platform) && !skipped(step),
                invalid(format!("step {} unavailable at gate", step.name))
            );
            if let Err(why) = judged(step, "", platform).prerequisite() {
                let guard = guards.as_ref().is_some_and(|r| {
                    r.steps.iter().any(|guard| {
                        matches!(
                            guard.name.as_str(),
                            "test-plans" | "layers" | "literals" | "structure"
                        ) && guard.name == step.name
                            && guard.run_for(platform) == step.run_for(platform)
                    })
                });
                ensure!(guard, refused(why));
            }
            for need in step.needs() {
                if let crate::Need::Step(name) = need {
                    names.insert(name);
                }
            }
        }
        if names.len() == count {
            break;
        }
    }
    if whole.is_some() || kept_full(b) && !kept_repository(b) {
        names.extend(
            recipe
                .steps
                .iter()
                .filter(|s| s.applies(platform) && skipped(s))
                // A skipped repository pack is replaced during execution.
                // A unit with no selected pack uses synthetic packing.
                .filter(|s| whole.is_some() || s.name != "pack")
                .map(|s| s.name.clone()),
        );
    }
    recipe.steps.retain(|s| names.contains(&s.name));
    ensure!(
        recipe.steps.len() == names.len(),
        invalid("missing compile prerequisite")
    );
    Ok(())
}

// Capture the ordinary gate while the checked-out tree and its comparison
// are available, before compile-only selection can remove a required step.
pub(super) fn evidence(
    recipe: &Recipe,
    whole: Option<&whole::Whole>,
    checks: bool,
    b: &Value,
    tree: &str,
    rev: u64,
) -> Value {
    let mut rows = Vec::new();
    if checks {
        rows.extend(
            generated_checks("gate")
                .map(|name| json!({"name":format!("checks-{name}"),"status":"pass"})),
        );
    }
    for step in &recipe.steps {
        let plan = whole.and_then(|w| w.steps.get(&step.name));
        let skip = match plan {
            Some(p) => p.trigger_skip,
            None => step.trigger_skip_for(&request::trigger(b), "gate".into()),
        };
        if skip.is_some() && step.name == "pack" {
            continue;
        }
        let mut row =
            json!({"name":step.name,"status":if skip.is_some() {"skipped"} else {"pass"}});
        if let Some(reason) = skip {
            row["trigger_skip"] = json!(reason);
        }
        if let Some(selection) = plan.and_then(|p| p.selection) {
            row["selection"] = json!(selection);
        }
        rows.push(row);
    }
    if !rows.iter().any(|row| row["name"] == "pack") {
        rows.push(json!({"name":"pack","status":"pass"}));
    }
    json!({"build":rows,"tests":whole.map(|w|&w.test_plan),"tree":tree,"base":b["base"],"recipe_rev":rev})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(recipe: &mut Recipe, b: &Value, platform: Platform) -> Result<()> {
        super::select(recipe, b, platform, None, false).map(drop)
    }

    #[test]
    fn quick_checks_are_generated_only_for_the_configured_judge() {
        let mut r = Recipe::parse(include_str!("../../../../recipe.toml")).unwrap();
        let b = json!({"purpose":"gate","repo":"second","compile_only":{"quick_steps":["checks-change","checks-units"]}});
        super::select(&mut r, &b, Platform::Linux, None, true).unwrap();
        add_quick_checks(&mut r, &b, "main").unwrap();
        assert_eq!(
            r.steps.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["checks-change", "checks-units", "compile"]
        );
        assert_eq!(
            r.steps[0].run_for(Platform::Linux),
            Some("\"$HGL_AI_CHECKS\" change --base main")
        );
        assert_eq!(
            r.steps[1].run_for(Platform::Linux),
            Some("\"$HGL_AI_CHECKS\" units --base main")
        );
        let mut unjudged = Recipe::parse(include_str!("../../../../recipe.toml")).unwrap();
        let home = json!({"purpose":"gate","repo":crate::unit::HOME,"compile_only":{"quick_steps":["checks-change","checks-units"]}});
        assert!(super::select(&mut unjudged, &home, Platform::Linux, None, false).is_err());
    }

    #[test]
    fn repository_gate_selects_the_checks_library_on_both_hosts() {
        for platform in [Platform::Linux, Platform::Macos] {
            let mut recipe = Recipe::parse(include_str!("../../../../recipe.toml")).unwrap();
            select(
                &mut recipe,
                &json!({"purpose":"gate","compile_only":{}}),
                platform,
            )
            .unwrap();
            assert_eq!(recipe.steps.len(), 1);
            assert_eq!(recipe.steps[0].name, "compile");
        }
    }

    #[test]
    fn kept_unit_gate_lints_integration_without_changing_the_landers_rows() {
        let mut recipe = Recipe::parse(include_str!("../../recipe.toml")).unwrap();
        let b = json!({"purpose":"gate","full":true,"compile_only":{"keep":{}}});
        let before = evidence(&recipe, None, true, &b, "tree", 1);
        select(&mut recipe, &b, Platform::Linux).unwrap();
        add_integration_lint(&mut recipe, Platform::Linux, &b).unwrap();
        assert_eq!(evidence(&recipe, None, true, &b, "tree", 1), before);
        let lint = recipe.steps.iter().find(|s| s.name == "clippy").unwrap();
        assert_eq!(
            lint.run_for(Platform::Linux),
            Some(format!("{UNIT_LINT} && {INTEGRATION_LINT}").as_str())
        );
    }

    #[test]
    fn unit_gate_keeps_the_legacy_pack_and_its_checks() {
        let mut recipe = Recipe::parse(include_str!("../../recipe.toml")).unwrap();
        select(
            &mut recipe,
            &json!({"purpose":"gate","compile_only":{}}),
            Platform::Linux,
        )
        .unwrap();
        assert_eq!(
            recipe
                .steps
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["fmt", "clippy", "compile"]
        );
    }

    #[test]
    fn marked_producer_requires_a_known_prerequisite() {
        let mut recipe = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "prepare"
run = "sh prepare.sh"
[[step]]
name = "test-programs"
compile = "suites"
run = "sh build-test-programs.sh"
needs = ["step:prepare"]
"#,
        )
        .unwrap();
        let request = json!({"purpose":"gate","compile_only":{}});
        let error = select(&mut recipe, &request, Platform::Linux).unwrap_err();
        assert_eq!(
            error.to_string(),
            "recipe: unknown compile step prepare: recipe step lacks compile"
        );
        recipe.steps[0].compile = Some(CompileKind::Build);
        select(&mut recipe, &request, Platform::Linux).unwrap();
        assert_eq!(recipe.steps.len(), 2);
    }

    #[test]
    fn producers_dependencies_and_requested_checks_only() {
        let recipe = Recipe::parse(
            r#"
repo="demo"
[[step]]
name="fmt"
run="cargo fmt --check"
[[step]]
name="generate"
run="cargo check"
[[step]]
name="compile"
run="cargo test --no-run --message-format=json"
parser="cargo"
needs=["step:generate"]
[[step]]
name="lint"
run="cargo clippy"
[[step]]
name="suite"
run="cargo test"
[[step]]
name="report"
run="sh report.sh"
artifacts=["report.txt"]
[[step]]
name="python"
run="python -m unittest"
[[step]]
name="shell"
run="sh tests/run.sh"
"#,
        )
        .unwrap();
        let plan = |quick: Value| {
            let mut r = recipe.clone();
            select(
                &mut r,
                &json!({"purpose":"gate","compile_only":{"quick_steps":quick}}),
                Platform::Linux,
            )?;
            Ok::<_, anyhow::Error>(r.steps.into_iter().map(|s| s.name).collect::<Vec<_>>())
        };
        assert_eq!(plan(json!([])).unwrap(), ["generate", "compile"]);
        assert_eq!(
            plan(json!(["fmt"])).unwrap(),
            ["fmt", "generate", "compile"]
        );
        assert!(plan(json!(["suite"])).is_err());
        assert!(plan(json!(["unknown"])).is_err());
        for name in ["shell", "python"] {
            assert!(plan(json!([name])).is_err());
        }
        let mut renamed = recipe.clone();
        renamed.steps[1].run = crate::recipe::Run::One("cargo build".into());
        let mut incomplete = renamed.clone();
        incomplete.steps.remove(2);
        assert!(
            select(
                &mut incomplete,
                &json!({"purpose":"gate","compile_only":{}}),
                Platform::Linux
            )
            .is_err()
        );
        renamed.steps[2].needs.clear();
        renamed.steps[2].name = "suites".into();
        renamed.steps[2].run = crate::recipe::Run::One("sh pack.sh".into());
        select(
            &mut renamed,
            &json!({"purpose":"gate","compile_only":{}}),
            Platform::Linux,
        )
        .unwrap();
        assert_eq!(renamed.steps[0].name, "generate");
        assert_eq!(renamed.steps[1].name, "suites");
        renamed.steps[1].needs.push("step:generate".into());
        renamed.steps[0].run = crate::recipe::Run::One("sh tests/run.sh".into());
        assert!(
            select(
                &mut renamed,
                &json!({"purpose":"gate","compile_only":{}}),
                Platform::Linux
            )
            .is_err()
        );
    }

    #[test]
    fn an_unmarked_cargo_command_outside_the_list_is_refused() {
        let plan = |run: &str| {
            let mut recipe = Recipe::parse(&format!(
                "repo = 'demo'\n[[step]]\nname = 'compile'\nparser = 'cargo'\n\
                 run = 'cargo test --no-run --message-format=json'\n\
                 [[step]]\nname = 'other'\nrun = '{run}'\n"
            ))
            .unwrap();
            let b = json!({"purpose":"gate","compile_only":{}});
            select(&mut recipe, &b, Platform::Linux).map(|()| recipe.steps.len())
        };
        assert_eq!(
            plan("cargo xtask").unwrap_err().to_string(),
            "recipe: unknown compile step other: recipe step lacks compile"
        );
        for left_out in ["cargo test", "sh report.sh"] {
            assert_eq!(plan(left_out).unwrap(), 1, "{left_out}");
        }
    }

    #[test]
    fn only_a_script_that_makes_the_archive_has_members() {
        for (unit, members) in [
            ("bridge", &["lib", "contracts"][..]),
            ("coordinator", &["lib", "unit", "contracts"]),
            ("deploy", &["unit", "agent", "contracts"]),
            ("install", &["unit", "contracts"]),
            ("console", &[]),
        ] {
            let script = format!("tar -cf \"$out/{unit}-tests.tar\" units contracts\n");
            assert_eq!(archive_members(unit, &script), members, "{unit}");
            let plain = include_str!("../../pack.sh");
            assert!(archive_members(unit, plain).is_empty(), "{unit}");
        }
    }
}
