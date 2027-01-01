//! Which steps of a landed build recipe compile a gate, as the builder selects them
//! (units/builder/src/lane/compile.rs and contracts/README.md, "Compile group gates").
//! Here it only says whether a landing rule can work. Nothing is built by it.
use crate::{
    git::GitWorkspace,
    plan::{self, REPOSITORY},
};
use anyhow::{Context, Result};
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

/// Why one target cannot be compiled on one platform. `None`: it can.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Faults {
    /// Ahead of a full gate, whose test programs are kept.
    pub kept: Option<Fault>,
    /// As the whole proof of a group.
    pub group: Option<Fault>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Steps were selected, and none makes test programs.
    NoSuites,
    Invalid(String),
}

/// The files on `main` that the plan of one target follows from.
#[derive(Default)]
struct Files<'a> {
    recipe: Option<&'a str>,
    pack: Option<&'a str>,
    /// Of [REPOSITORY]: a release cut of it goes by the nightly's steps.
    release: bool,
}

/// Each step that runs here for the trigger, by its name.
struct Step<'a> {
    value: &'a Value,
    command: &'a str,
    role: Option<Role>,
}

/// The producers of a recipe with all they need. Whether one makes test programs, or why
/// the builder refuses the recipe.
fn select(
    recipe: &Value,
    pack: Option<&str>,
    unit: &str,
    platform: &str,
    trigger: &str,
) -> Result<(BTreeSet<String>, bool), String> {
    let (os, cpu) = plan::host(platform).map_err(|e| e.to_string())?;
    let resources = recipe["resource"].as_array().into_iter().flatten();
    for resource in resources {
        let platforms = resource["platforms"].as_array();
        if platforms.is_some_and(|all| all.iter().any(|name| name == os)) {
            return Err("a resource command is not reviewed".into());
        }
    }
    let mut steps = BTreeMap::new();
    for value in recipe["step"].as_array().ok_or("the recipe has no steps")? {
        let name = value["name"].as_str().ok_or("a step has no name")?;
        let Some(command) = plan::command(value, os, cpu) else {
            continue;
        };
        let on: Option<Vec<String>> = match value.get("on") {
            None => None,
            Some(on) => Some(
                serde_json::from_value(on.clone())
                    .map_err(|_| format!("step {name} has unreadable triggers"))?,
            ),
        };
        if trigger_skip(on.as_deref(), trigger).is_some() {
            continue;
        }
        let role = match value.get("compile").map(|role| role.as_str()) {
            None => classify(command),
            Some(Some("check")) => Some(Role::Check),
            Some(Some("build")) => Some(Role::Build),
            Some(Some("suites")) => Some(Role::Suites),
            Some(_) => return Err(format!("step {name} has an unknown compile role")),
        };
        let step = Step {
            value,
            command,
            role,
        };
        if steps.insert(name, step).is_some() {
            return Err(format!("two steps have the name {name}"));
        }
    }
    let (mut left, mut suites) = (Vec::new(), false);
    for (name, step) in &steps {
        let cargo = step.value["parser"] == "cargo";
        match step.role {
            Some(Role::Suites | Role::Build) => {
                let marked = step.value.get("compile").is_some();
                suites |= step.role == Some(Role::Suites) && (marked || cargo);
                left.push(*name);
            }
            None if cargo || matches!(*name, "compile" | "build" | "pack") => {
                return Err(format!("step {name} lacks compile"));
            }
            _ => {}
        }
    }
    let mut names = BTreeSet::new();
    while let Some(name) = left.pop() {
        if !names.insert(name.to_owned()) {
            continue;
        }
        let step = steps
            .get(name)
            .ok_or_else(|| format!("step {name} is needed and does not run"))?;
        if step.role.is_none() {
            return Err(format!("step {name} lacks compile"));
        }
        let needs = step.value["needs"].as_array().into_iter().flatten();
        for need in needs.filter_map(Value::as_str) {
            // A bare name is a step too.
            match need.split_once(':') {
                None => left.push(need),
                Some(("step", need)) => left.push(need),
                Some(_) => {}
            }
        }
    }
    let mut packers = names.iter().filter(|name| {
        let step = steps.get(name.as_str());
        step.is_some_and(|step| step.command == PACK)
    });
    if packers.next().is_some() {
        if packers.next().is_some() {
            return Err("two steps run pack.sh".into());
        }
        let script = pack.ok_or("pack.sh is missing")?;
        let digest = format!("{:x}", Sha256::digest(script.trim_end().as_bytes()));
        let reviewed = |(of, known): &(&str, &str)| (*of == "*" || *of == unit) && *known == digest;
        if !PACKERS.iter().any(reviewed) {
            return Err("pack.sh is not reviewed for compilation alone".into());
        }
    }
    Ok((names, suites))
}

fn faults(files: &Files<'_>, unit: &str, platform: &str) -> Faults {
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
    let triggers: &[&str] = if files.release {
        &["pull-request", "nightly"]
    } else {
        &["pull-request"]
    };
    let mut found = Faults::default();
    for trigger in triggers {
        match select(&recipe, files.pack, unit, platform, trigger) {
            Err(why) => return both(&why),
            Ok((names, suites)) => {
                if names.is_empty() {
                    let why = Fault::Invalid("no step compiles".into());
                    found.group.get_or_insert(why);
                }
                if !suites {
                    found.kept.get_or_insert(Fault::NoSuites);
                }
            }
        }
    }
    found
}

/// What stands in the way of each target on each of its platforms, by the recipes of
/// `main`. An error says that they could not be read, and nothing of what they hold.
pub(crate) async fn read(
    ws: &GitWorkspace,
    main: &str,
    repo: &str,
    targets: &[(String, Vec<String>)],
) -> Result<BTreeMap<(String, String), Faults>> {
    let units = ws.unit_manifests(main, "units/ on main", &[]).await?;
    let mut names = Vec::new();
    for (unit, _) in targets {
        let dir = plan::recipe_dir(repo, unit, units.contains_key(unit));
        names.extend(["recipe.toml", "pack.sh"].map(|file| format!("{main}:{dir}{file}")));
    }
    names.push(format!("{main}:tests.toml"));
    let mut texts = ws.texts(&names).await?;
    let release = match texts.pop().flatten() {
        Some(text) => toml::from_str::<Value>(&text)
            .ok()
            .context("tests.toml cannot be read")?
            .get("release")
            .is_some(),
        None => false,
    };
    let mut found = BTreeMap::new();
    for ((unit, platforms), [recipe, pack]) in targets.iter().zip(texts.as_chunks::<2>().0) {
        let files = Files {
            recipe: recipe.as_deref(),
            pack: pack.as_deref(),
            release: unit == REPOSITORY && release,
        };
        for platform in platforms {
            let key = (unit.clone(), platform.clone());
            found.insert(key, faults(&files, unit, platform));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: &str = "linux-x86_64";

    fn of(recipe: &str) -> Faults {
        let files = Files {
            recipe: Some(recipe),
            ..Files::default()
        };
        faults(&files, REPOSITORY, LINUX)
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
                "step make is needed and does not run",
            ),
            (
                &format!("{good}needs=['make']\n[[step]]\nname='make'\nrun='sh make.sh'\n"),
                "step make lacks compile",
            ),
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
        let files = Files {
            recipe: Some(&format!("{suites}on=['pull-request']\n")),
            release: true,
            ..Files::default()
        };
        let found = faults(&files, REPOSITORY, LINUX);
        assert_eq!(found.kept, Some(Fault::NoSuites));
    }

    #[test]
    fn a_pack_script_counts_only_as_it_was_reviewed() {
        let recipe = "[[step]]\nname='compile'\nrun='sh pack.sh'\nparser='cargo'\n";
        let of = |pack| {
            let files = Files {
                recipe: Some(recipe),
                pack,
                ..Files::default()
            };
            faults(&files, "lander", LINUX)
        };
        assert_eq!(of(Some(include_str!("../pack.sh"))), Faults::default());
        let why = invalid("pack.sh is not reviewed for compilation alone");
        assert_eq!(of(Some("cargo test")).group, why);
        assert_eq!(of(None).kept, invalid("pack.sh is missing"));
    }

    #[test]
    fn the_landed_recipe_of_this_unit_can_compile_ahead() {
        let files = Files {
            recipe: Some(include_str!("../recipe.toml")),
            pack: Some(include_str!("../pack.sh")),
            release: false,
        };
        assert_eq!(faults(&files, "lander", LINUX), Faults::default());
    }
}
