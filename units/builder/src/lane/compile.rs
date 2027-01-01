//! Select producers from the landed build recipe only. tests.toml is an
//! input to packing, never a source of steps for this build.
use super::*;
use crate::recipe::{CompileKind, RecipeError};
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
) -> Result<()> {
    if let Some(step) = recipe.steps.iter_mut().find(|s| {
        s.run_for(platform) == Some(UNIT_LINT)
            && matches!(s.compile, None | Some(CompileKind::Check))
            && s.cwd == "."
            && s.on.is_none()
            && s.target.is_none()
            && s.package.is_none()
    }) {
        step.run = crate::recipe::Run::One(format!("{UNIT_LINT} && {INTEGRATION_LINT}"));
    } else if kept_full(b) {
        // A kept plan has at least one active producer. Run the lint before
        // the first active command, even if that command ends with an exit.
        let trigger = request::trigger(b);
        let step = recipe
            .steps
            .iter_mut()
            .find(|s| !skipped(s, None, &trigger))
            .ok_or_else(|| invalid("no active build step for integration lint"))?;
        let run = step.run_for(platform).context("missing build command")?;
        let depth = Path::new(&step.cwd)
            .components()
            .filter(|c| matches!(c, std::path::Component::Normal(_)))
            .count();
        let lint = if depth == 0 {
            INTEGRATION_LINT.to_owned()
        } else {
            format!("(cd {} && {INTEGRATION_LINT})", "../".repeat(depth))
        };
        step.run = crate::recipe::Run::One(format!("{lint} || exit $?\n{run}"));
    } else {
        let name = "integration-clippy";
        ensure!(
            !recipe.steps.iter().any(|s| s.name == name),
            invalid("reserved integration-clippy step name")
        );
        let step = json!({
            "name": name, "run": INTEGRATION_LINT, "parser": "cargo",
            "needs": ["tool:cargo"], "time": "30m"
        });
        recipe.steps.insert(0, serde_json::from_value(step)?);
    }
    Ok(())
}

// Only reviewed shell commands and literal Cargo arguments. In particular
// never accept Cargo aliases or arguments after a test separator.
fn classify(cmd: &str) -> Option<CompileKind> {
    match cmd {
        "sh pack.sh"
        | "cargo test --locked --manifest-path units/checks/Cargo.toml --lib --no-run --message-format=json"
        | "cargo build --release --locked --test contracts --message-format=json"
        | "cargo build --release --locked --tests --features integration --message-format=json" => {
            return Some(CompileKind::Suites);
        }
        "cargo fmt --check"
        | "cargo fmt --check && rustfmt --edition 2024 --check src/lib.rs"
        | "cargo fmt --check && rustfmt --edition 2024 --check src/main.rs"
        | "cargo clippy --all-targets --all-features --locked -- -D warnings"
        | "cargo clippy"
        | UNIT_LINT => return Some(CompileKind::Check),
        _ => (),
    }
    let mut words = cmd.split_ascii_whitespace();
    if cmd.contains(['\n', '\r']) || words.next()? != "cargo" {
        return None;
    }
    let action = words.next()?;
    let mut no_run = false;
    let mut suites = action == "test";
    let mut messages = false;
    for arg in words {
        match arg {
            "--no-run" => no_run = true,
            "--tests" | "--all-targets" => suites = true,
            "--message-format=json" | "--message-format=json-render-diagnostics" => messages = true,
            "--locked" | "--release" | "--bins" | "--all-features" | "--workspace" => (),
            _ => return None,
        }
    }
    match action {
        "check" => Some(CompileKind::Check),
        "test" if !no_run => None,
        "build" | "test" if suites && messages => Some(CompileKind::Suites),
        "build" | "test" => Some(CompileKind::Build),
        _ => None,
    }
}

fn compile_kind(step: &crate::Step, platform: Platform) -> Option<CompileKind> {
    step.compile
        .or_else(|| classify(step.run_for(platform).unwrap_or_default()))
}

// Execute the reviewed text itself. A checkout can change pack.sh independently
// of the activated recipe, including between planning and running the step.
pub(super) fn pin_packers(
    lane: &Lane,
    src: &str,
    unit: &str,
    recipe: &mut Recipe,
    platform: Platform,
    whole: Option<&whole::Whole>,
    b: &Value,
) -> Result<&'static [&'static str]> {
    let mut archived: &[&str] = &[];
    let trigger = request::trigger(b);
    let mut packers = recipe.steps.iter_mut().filter(|step| {
        step.run_for(platform) == Some("sh pack.sh") && !skipped(step, whole, &trigger)
    });
    if let Some(step) = packers.next() {
        ensure!(packers.next().is_none(), invalid("ambiguous pack scripts"));
        ensure!(
            matches!(step.cwd.as_str(), "" | "."),
            invalid("unexpected pack directory")
        );
        let path = crate::unit::path(unit, "pack.sh");
        let script = lane.git(src, &["show", &format!("HEAD:{path}")])?;
        let digest = hex::encode(Sha256::digest(script.as_bytes()));
        // SHA-256 of reviewed pack.sh files without trailing whitespace.
        archived = match (unit, digest.as_str()) {
            (_, "b959b39c2c692d7a04b12da578ec13eef76d8a6a72f87db3ce26c337784f3f7b")
            | ("checks", "0b3cd3d05ccf69ebfbe9f5ffb913bddbdbbe0883f403698125ae656b0a6bc493") => &[],
            ("deploy", "11f2f1f32e00231c1b94b11ad440e865bb637f905af5ca83fbae939e9be1f159") => {
                &["unit", "agent", "contracts"]
            }
            ("install", "7c33dd739445b0fb3f98d86ed5ce449b3073c7d2c0e8005d769a3067eb6c8cd2") => {
                &["unit", "contracts"]
            }
            ("coordinator", "7e08d0bfe3bf62ad0b7c23e5aeb7eccf841d190352901f005077283e50c656c8") => {
                &["lib", "unit", "contracts"]
            }
            ("bridge", "b128922ede791668e7c4f5af774ff99f84556ec5beac6f2c1cede028a03195d0") => {
                &["lib", "contracts"]
            }
            _ => {
                return Err(
                    invalid(format!("unreviewed compile-only pack script for {unit}")).into(),
                );
            }
        };
        if !archived.is_empty() {
            // The release recipe unpacks artifacts/compile/<unit>-tests.tar.
            ensure!(
                step.name == "compile",
                invalid("wrong archive output directory")
            );
        }
        step.run = crate::recipe::Run::One(script);
    }
    Ok(archived)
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
) -> Result<Option<Recipe>> {
    if !kept_repository(b) {
        select_for(recipe, b, platform, None)?;
        return Ok(None);
    }
    let candidate = |trigger| -> Result<Recipe> {
        let mut copy = recipe.clone();
        select_steps(&mut copy, b, platform, None, &trigger)?;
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
) -> Result<()> {
    select_steps(recipe, b, platform, whole, &request::trigger(b))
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
    if b["repo"] == crate::unit::HOME {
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
        let cargo = s.parser == crate::ParserKind::Cargo;
        match compile_kind(s, platform) {
            Some(command @ (CompileKind::Suites | CompileKind::Build)) => {
                suites |= command == CompileKind::Suites && (s.compile.is_some() || cargo);
                names.insert(s.name.clone());
            }
            None if cargo || matches!(s.name.as_str(), "compile" | "build" | "pack") => {
                return Err(invalid(format!(
                    "unknown compile producer {}: recipe step lacks compile",
                    s.name
                ))
                .into());
            }
            _ => (),
        }
    }
    ensure!(suites, invalid("no test executable producer"));
    // The reviewed repository guards run the checks CLI, including the
    // structure guard's base setup. Match the entire command, never a prefix.
    let guards = if kept_repository(b) && b["repo"] == crate::unit::HOME {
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
            ensure!(
                compile_kind(step, platform).is_some()
                    || guards
                        .as_ref()
                        .is_some_and(|r| r.steps.iter().any(|guard| matches!(
                            guard.name.as_str(),
                            "test-plans" | "layers" | "literals" | "structure"
                        ) && guard.name == step.name
                            && guard.run_for(platform) == step.run_for(platform))),
                invalid(format!(
                    "unknown compile step {}: recipe step lacks compile",
                    step.name
                ))
            );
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
        super::select(recipe, b, platform, None).map(drop)
    }

    #[test]
    fn quick_checks_are_generated_only_for_the_ordinary_judge() {
        let mut r = Recipe::parse(include_str!("../../../../recipe.toml")).unwrap();
        let mut b = json!({"purpose":"gate","repo":crate::unit::HOME,"compile_only":{"quick_steps":["checks-change","checks-units"]}});
        select(&mut r, &b, Platform::Linux).unwrap();
        add_quick_checks(&mut r, &b, "main").unwrap();
        assert_eq!(
            r.steps.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["checks-change", "checks-units", "compile"]
        );
        b["repo"] = "demo".into();
        assert!(select(&mut r, &b, Platform::Linux).is_err());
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
}
