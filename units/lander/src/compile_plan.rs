//! Which steps of a landed build recipe compile a gate, as the builder selects them
//! (units/builder/src/lane/compile.rs and contracts/README.md, "Compile group gates").
//! Here it only says whether a landing rule can work. Nothing is built by it.
use crate::{
    git::GitWorkspace,
    plan::{self, CONTRACTS, KIT, REPOSITORY},
};
use anyhow::Result;
use hgl_ai_kit::kept_gate::trigger_skip;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// The role of a step, by its key `compile` or else by its command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Check,
    Build,
    Suites,
}

const PACK: &str = "sh pack.sh";

/// Whole commands that the builder has reviewed. Its list and this one become one list in
/// the kit before a group lands on its compilation.
const REVIEWED: [(Role, &str); 10] = [
    (Role::Suites, PACK),
    (
        Role::Suites,
        "cargo test --locked --manifest-path units/checks/Cargo.toml --lib --no-run --message-format=json",
    ),
    (
        Role::Suites,
        "cargo build --release --locked --test contracts --message-format=json",
    ),
    (
        Role::Suites,
        "cargo build --release --locked --tests --features integration --message-format=json",
    ),
    (Role::Check, "cargo fmt --check"),
    (
        Role::Check,
        "cargo fmt --check && rustfmt --edition 2024 --check src/lib.rs",
    ),
    (
        Role::Check,
        "cargo fmt --check && rustfmt --edition 2024 --check src/main.rs",
    ),
    (
        Role::Check,
        "cargo clippy --all-targets --all-features --locked -- -D warnings",
    ),
    (Role::Check, "cargo clippy"),
    (
        Role::Check,
        "cargo clippy --all-targets --locked -- -D warnings",
    ),
];

/// SHA-256 of each reviewed `pack.sh` without trailing whitespace, with the one unit that
/// may have it. `*`: each unit.
const PACKERS: [(&str, &str); 6] = [
    (
        "*",
        "b959b39c2c692d7a04b12da578ec13eef76d8a6a72f87db3ce26c337784f3f7b",
    ),
    (
        "checks",
        "0b3cd3d05ccf69ebfbe9f5ffb913bddbdbbe0883f403698125ae656b0a6bc493",
    ),
    (
        "deploy",
        "11f2f1f32e00231c1b94b11ad440e865bb637f905af5ca83fbae939e9be1f159",
    ),
    (
        "install",
        "7c33dd739445b0fb3f98d86ed5ce449b3073c7d2c0e8005d769a3067eb6c8cd2",
    ),
    (
        "coordinator",
        "7e08d0bfe3bf62ad0b7c23e5aeb7eccf841d190352901f005077283e50c656c8",
    ),
    (
        "bridge",
        "b128922ede791668e7c4f5af774ff99f84556ec5beac6f2c1cede028a03195d0",
    ),
];

fn classify(command: &str) -> Option<Role> {
    if let Some((role, _)) = REVIEWED.iter().find(|(_, known)| *known == command) {
        return Some(*role);
    }
    if command.contains(['\n', '\r']) {
        return None;
    }
    let words: Vec<_> = command.split_ascii_whitespace().collect();
    let ["cargo", action, args @ ..] = words.as_slice() else {
        return None;
    };
    let has = |names: &[&str]| args.iter().any(|arg| names.contains(arg));
    let messages = [
        "--message-format=json",
        "--message-format=json-render-diagnostics",
    ];
    let suites = ["--tests", "--all-targets"];
    let plain = [
        "--no-run",
        "--locked",
        "--release",
        "--bins",
        "--all-features",
        "--workspace",
    ];
    let known = |arg: &&str| messages.contains(arg) || suites.contains(arg) || plain.contains(arg);
    if !args.iter().all(known) {
        return None;
    }
    match *action {
        "check" => Some(Role::Check),
        "test" if !has(&["--no-run"]) => None,
        "test" if has(&messages) => Some(Role::Suites),
        "build" if has(&suites) && has(&messages) => Some(Role::Suites),
        "build" | "test" => Some(Role::Build),
        _ => None,
    }
}

/// Whether a command runs tests with Cargo, whatever role its step claims.
fn runs_tests(command: &str) -> bool {
    let command = command.replace("\\\n", " ");
    command.split(['\n', '\r', ';', '&', '|']).any(|part| {
        let words: Vec<_> = part
            .split(|c: char| c.is_whitespace() || "'\"(){}`$".contains(c))
            .filter(|word| !word.is_empty())
            .take_while(|word| !word.starts_with('#') && *word != "--")
            .collect();
        let cargo = |word: &&str| word.rsplit('/').next() == Some("cargo");
        let Some(at) = words.iter().position(cargo) else {
            return false;
        };
        let mut args = words[at + 1..].iter().copied();
        let action = loop {
            match args.next() {
                Some("--config" | "--color" | "-Z" | "-C") => _ = args.next(),
                Some(word) if word.starts_with(['-', '+']) => {}
                action => break action,
            }
        };
        let quiet: &[&str] = match action {
            Some("test" | "t" | "bench") => &["--no-run"],
            Some("nextest") => &["--no-run", "list", "archive"],
            _ => return false,
        };
        !args.any(|arg| quiet.contains(&arg))
    })
}

/// Why one target cannot be compiled on one platform. `None`: it can.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Faults {
    /// Ahead of a full gate, whose test programs are kept, with its quick steps.
    pub kept: Option<Fault>,
    /// As the whole proof of a group.
    pub group: Option<Fault>,
}

impl Faults {
    /// Each use without a known fault is unknown.
    pub fn unread(mut self, why: &str) -> Self {
        for fault in [&mut self.kept, &mut self.group] {
            fault.get_or_insert_with(|| Fault::Unread(why.into()));
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Steps were selected, and none makes test programs.
    NoSuites,
    Invalid(String),
    /// It is not known.
    Unread(String),
}

/// By target and platform. The platform is empty where the target's are not known.
pub(crate) type Plans = BTreeMap<(String, String), Faults>;

/// The files on `main` that the plan of one target follows from.
struct Files<'a> {
    recipe: Option<&'a str>,
    pack: Option<&'a str>,
    /// Of [REPOSITORY]: a release cut of it goes by the nightly's steps. An error says
    /// why that is not known.
    release: Result<bool, &'static str>,
}

/// One target of one repository on one platform.
#[derive(Clone, Copy)]
struct Target<'a> {
    repo: &'a str,
    unit: &'a str,
    platform: &'a str,
}

/// A step that runs here for the trigger.
struct Step<'a> {
    value: &'a Value,
    name: &'a str,
    command: &'a str,
    role: Option<Role>,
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

fn needs(step: &Value) -> impl Iterator<Item = (&str, &str)> {
    list(step, "needs").filter_map(|text| need(text.as_str()?))
}

/// What the builder asks of a whole recipe before it selects from it, whatever the
/// platform of a step: known roles, and needs that are declared or stand before it.
fn validate(recipe: &Value) -> Result<(), String> {
    let declared = |key: &str, name: &str| list(recipe, key).any(|row| row["name"] == name);
    let mut seen = BTreeSet::new();
    for step in recipe["step"].as_array().ok_or("the recipe has no steps")? {
        let name = step["name"].as_str().ok_or("a step has no name")?;
        let role = step.get("compile").map(|role| role.as_str());
        if !matches!(role, None | Some(Some("check" | "build" | "suites"))) {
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
        let role = match value["compile"].as_str() {
            None => classify(command),
            Some("check") => Some(Role::Check),
            Some("build") => Some(Role::Build),
            Some(_) => Some(Role::Suites),
        };
        steps.push(Step {
            value,
            name,
            command,
            role,
        });
    }
    Ok(steps)
}

/// The steps that compile, and whether one makes test programs.
fn producers<'a>(steps: &[Step<'a>]) -> Result<(Vec<&'a str>, bool), String> {
    let (mut names, mut suites) = (Vec::new(), false);
    for step in steps {
        let cargo = step.value["parser"] == "cargo";
        match step.role {
            Some(Role::Suites | Role::Build) => {
                let marked = step.value.get("compile").is_some();
                suites |= step.role == Some(Role::Suites) && (marked || cargo);
                names.push(step.name);
            }
            None if cargo || matches!(step.name, "compile" | "build" | "pack") => {
                return Err(format!("step {} lacks compile", step.name));
            }
            _ => {}
        }
    }
    Ok((names, suites))
}

/// A guard of this repository itself, which the builder takes as a quick step only with
/// the whole command that it was built with.
fn is_guard(step: &Step<'_>, target: Target<'_>) -> bool {
    let named = matches!(
        step.name,
        "test-plans" | "layers" | "literals" | "structure"
    );
    if !named || (target.repo, target.unit) != ("hgl-ai", REPOSITORY) {
        return false;
    }
    let own = toml::from_str::<Value>(include_str!("../../../recipe.toml")).unwrap_or_default();
    let host = plan::host(target.platform).ok();
    host.is_some_and(|(os, cpu)| {
        list(&own, "step").any(|guard| {
            guard["name"] == step.name && plan::command(guard, os, cpu) == Some(step.command)
        })
    })
}

/// Why the builder refuses these steps with all they need. `quick`: the quick steps of a
/// kept compilation are among them.
fn check<'a>(
    steps: &[Step<'a>],
    mut left: Vec<&'a str>,
    quick: bool,
    pack: Option<&str>,
    target: Target<'_>,
) -> Result<(), String> {
    let (mut names, mut packer) = (BTreeSet::new(), None);
    while let Some(name) = left.pop() {
        if !names.insert(name) {
            continue;
        }
        let step = steps.iter().find(|step| step.name == name);
        let step = step.ok_or_else(|| format!("step {name} is needed and does not run"))?;
        if step.role.is_none() && !(quick && is_guard(step, target)) {
            return Err(format!("step {name} lacks compile"));
        }
        if runs_tests(step.command) {
            return Err(format!("step {name} runs tests"));
        }
        if step.command == PACK && packer.replace(step).is_some() {
            return Err("two steps run pack.sh".into());
        }
        let steps = needs(step.value).filter(|(kind, _)| *kind == "step");
        left.extend(steps.map(|(_, name)| name));
    }
    let Some(step) = packer else { return Ok(()) };
    let script = pack.ok_or("pack.sh is missing")?;
    let digest = format!("{:x}", Sha256::digest(script.trim_end().as_bytes()));
    check_packer(step, &digest, target.unit)
}

fn check_packer(step: &Step<'_>, digest: &str, unit: &str) -> Result<(), String> {
    if !matches!(step.value["cwd"].as_str(), None | Some("" | ".")) {
        return Err("pack.sh runs in another directory".into());
    }
    let reviewed = |(of, known): &&(&str, &str)| (*of == "*" || *of == unit) && *known == digest;
    let (of, _) = PACKERS
        .iter()
        .find(reviewed)
        .ok_or("pack.sh is not reviewed for compilation alone")?;
    // The others leave an archive where the release looks for that of this step.
    if !matches!(*of, "*" | "checks") && step.name != "compile" {
        return Err("the step of an archiving pack.sh is not named compile".into());
    }
    Ok(())
}

fn faults(files: &Files<'_>, target: Target<'_>) -> Faults {
    let both = |why: &str| Faults {
        kept: Some(Fault::Invalid(why.into())),
        group: Some(Fault::Invalid(why.into())),
    };
    let Some(recipe) = files.recipe else {
        return both("recipe.toml is missing");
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
        let chosen = steps.and_then(|steps| Ok((producers(&steps)?, steps)));
        let ((names, suites), steps) = match chosen {
            Ok(chosen) => chosen,
            Err(why) => return both(&why),
        };
        // The train asks for each of these beside the programs (`RecipePlan::read`).
        let quick = steps.iter().map(|step| step.name);
        let quick = quick.filter(|name| !matches!(*name, "compile" | "pack"));
        let kept = names.iter().copied().chain(quick).collect();
        let kept = match check(&steps, kept, true, files.pack, target) {
            Err(why) => Some(Fault::Invalid(why)),
            Ok(()) if !suites => Some(Fault::NoSuites),
            Ok(()) => None,
        };
        let group = if names.is_empty() {
            Err("no step compiles".into())
        } else {
            check(&steps, names, false, files.pack, target)
        };
        found.kept = found.kept.or(kept);
        found.group = found.group.or(group.err().map(Fault::Invalid));
    }
    match files.release {
        Ok(_) => found,
        Err(why) => found.unread(why),
    }
}

/// Where the builder takes a target's `pack.sh` from, also where its recipe is a reviewed
/// one. The kit's package is that of the contracts.
fn pack_path(unit: &str) -> String {
    match unit {
        REPOSITORY => "pack.sh".into(),
        KIT | CONTRACTS => format!("{KIT}/pack.sh"),
        unit => format!("units/{unit}/pack.sh"),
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
    let texts = ws.texts(&names).await?;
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
            recipe: recipe.as_deref(),
            pack: pack.as_deref(),
            release,
        };
        for platform in platforms {
            let target = Target {
                repo,
                unit,
                platform,
            };
            let key = (unit.clone(), platform.clone());
            found.insert(key, faults(&files, target));
        }
    }
    Ok(found)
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
            repo: "demo",
            unit,
            platform: LINUX,
        }
    }

    fn files<'a>(recipe: &'a str, pack: Option<&'a str>) -> Files<'a> {
        Files {
            recipe: Some(recipe),
            pack,
            release: Ok(false),
        }
    }

    fn of(recipe: &str) -> Faults {
        faults(&files(recipe, None), target(REPOSITORY))
    }

    fn invalid(why: &str) -> Option<Fault> {
        Some(Fault::Invalid(why.into()))
    }

    #[test]
    fn commands_have_the_role_that_the_builder_gives_them() {
        for (command, role) in [
            (PACK, Some(Role::Suites)),
            ("cargo clippy", Some(Role::Check)),
            ("cargo check --workspace", Some(Role::Check)),
            ("cargo build --release", Some(Role::Build)),
            ("cargo build --tests", Some(Role::Build)),
            (
                "cargo build --tests --message-format=json",
                Some(Role::Suites),
            ),
            ("cargo test --no-run", Some(Role::Build)),
            (
                "cargo test --no-run --message-format=json",
                Some(Role::Suites),
            ),
            ("cargo test", None),
            ("cargo test --no-run -- --ignored", None),
            ("cargo nextest --no-run", None),
            ("cargo build\ncargo test", None),
            ("sh build.sh", None),
        ] {
            assert_eq!(classify(command), role, "{command}");
        }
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
        // The builder takes an unmarked command's programs from Cargo's messages alone.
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
                "step build lacks compile",
            ),
            (
                "[[step]]\nname='suite'\nrun='cargo test'\nparser='cargo'\n",
                "step suite lacks compile",
            ),
            (
                &format!("{good}needs=['step:make']\n"),
                "step build needs step make, which is not before it",
            ),
            (
                &format!("[[step]]\nname='make'\nrun='sh make.sh'\n{good}needs=['make']\n"),
                "step make lacks compile",
            ),
            (
                &format!(
                    "[[step]]\nname='make'\nrun='make'\nplatforms=['macos']\n{good}needs=['make']\n"
                ),
                "step make is needed and does not run",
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
        assert_eq!(none.group, invalid("no step compiles"));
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
        let recipe = format!("{suites}on=['pull-request']\n");
        let mut files = files(&recipe, None);
        files.release = Ok(true);
        let found = faults(&files, target(REPOSITORY));
        assert_eq!(found.kept, Some(Fault::NoSuites));
    }

    #[test]
    fn a_step_that_runs_tests_serves_neither_whatever_its_role() {
        for (command, runs) in [
            ("cargo test", true),
            ("cargo +nightly --config a=1 test --locked", true),
            ("cargo build && cargo t", true),
            ("sh -c 'cargo test'", true),
            ("cargo test -- --no-run", true),
            ("cargo nextest run", true),
            ("cargo test \\\n  --no-run", false),
            ("cargo build --test contracts", false),
            ("cargo build -p test", false),
            ("cargo build # cargo test", false),
            ("cargo nextest archive", false),
            ("sh test.sh", false),
        ] {
            assert_eq!(runs_tests(command), runs, "{command}");
        }
        let tests = "[[step]]\nname='all'\nrun='cargo test'\n";
        let why = invalid("step all runs tests");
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
        assert_eq!(found.kept, invalid("step lint lacks compile"));
        assert_eq!(found.group, None);
        assert_eq!(of(&format!("{lint}compile='check'\n")), Faults::default());
        assert_eq!(of(&format!("{lint}on=['nightly']\n")), Faults::default());
        let needs = format!(
            "[[step]]\nname='set-up'\nrun='sh a.sh'\non=['nightly']\n\
             {lint}compile='check'\nneeds=['set-up']\n"
        );
        let why = invalid("step set-up is needed and does not run");
        assert_eq!(of(&needs).kept, why);
    }

    #[test]
    fn the_guards_of_this_repository_are_quick_steps_by_their_whole_command() {
        let own = include_str!("../../../recipe.toml");
        let here = |recipe: &str, repo| {
            let target = Target {
                repo,
                ..target(REPOSITORY)
            };
            faults(&files(recipe, None), target)
        };
        assert_eq!(here(own, "hgl-ai"), Faults::default());
        let why = |found: Faults| matches!(found.kept, Some(Fault::Invalid(_)));
        assert!(why(here(own, "demo")));
        let changed = own.replacen("-- literals", "-- literals --all", 1);
        assert_ne!(changed, own);
        assert!(why(here(&changed, "hgl-ai")));
    }

    #[test]
    fn an_unreadable_release_plan_hides_no_fault_of_the_recipe() {
        assert_eq!(has_release(None), Ok(false));
        assert_eq!(has_release(Some("[release]\n")), Ok(true));
        let recipe = "[[step]]\nname='build'\nrun='cargo build'\n";
        let mut files = files(recipe, None);
        files.release = has_release(Some("["));
        let found = faults(&files, target(REPOSITORY));
        assert_eq!(found.kept, Some(Fault::NoSuites));
        let why = Fault::Unread("tests.toml cannot be read".into());
        assert_eq!(found.group, Some(why));
    }

    #[test]
    fn a_pack_script_counts_only_as_it_was_reviewed() {
        let recipe = "[[step]]\nname='compile'\nrun='sh pack.sh'\nparser='cargo'\n";
        let of = |recipe: &str, pack, unit| faults(&files(recipe, pack), target(unit)).group;
        let own = Some(include_str!("../pack.sh"));
        assert_eq!(of(recipe, own, "lander"), None);
        assert_eq!(of(&format!("{recipe}cwd='.'\n"), own, "lander"), None);
        let why = invalid("pack.sh runs in another directory");
        assert_eq!(of(&format!("{recipe}cwd='sub'\n"), own, "lander"), why);
        let why = invalid("pack.sh is not reviewed for compilation alone");
        assert_eq!(of(recipe, Some("cargo test"), "lander"), why);
        let why = invalid("pack.sh is missing");
        assert_eq!(of(recipe, None, "lander"), why);
        // An archive goes where the release looks for it only from this step.
        let why = "the step of an archiving pack.sh is not named compile";
        for (name, unit, answer) in [
            ("compile", "deploy", Ok(())),
            ("build", "deploy", Err(why.to_owned())),
            ("build", "checks", Ok(())),
        ] {
            let step = Step {
                value: &Value::Null,
                name,
                command: PACK,
                role: Some(Role::Suites),
            };
            let (_, digest) = PACKERS.iter().find(|(of, _)| *of == unit).unwrap();
            assert_eq!(check_packer(&step, digest, unit), answer, "{name} {unit}");
        }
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
        let files = files(recipe, Some(include_str!("../pack.sh")));
        assert_eq!(faults(&files, target("lander")), Faults::default());
    }
}
