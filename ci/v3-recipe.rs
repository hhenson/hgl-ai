//! Temporary full-PR plan for one already selected unit (#2653). The enclosing
//! offline v3 step owns scheduling and limits. No fetch, artifact tester or upload.
//! `--pack` is the release tests of units instead, from their packs (v3-pack.rs).
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use hgl_ai_checks::recipe::{Arch, Need, Platform, Recipe, Run, Step, StepTrigger};
use hgl_ai_checks::test_time::paused;
use regex::{Captures, Regex};

#[path = "v3-pack.rs"]
mod pack;

fn run_for(step: &Step, platform: Platform, arch: Arch) -> Option<&str> {
    if step
        .platforms
        .as_ref()
        .is_some_and(|p| !p.contains(&platform))
        || step.arch.as_ref().is_some_and(|a| !a.contains(&arch))
        || step
            .on
            .as_ref()
            .is_some_and(|t| !t.contains(&StepTrigger::PullRequest))
    {
        return None;
    }
    match &step.run {
        Run::One(s) => Some(s),
        Run::PerPlatform(m) => m.get(env::consts::OS).or_else(|| m.get("default")),
    }
    .map(String::as_str)
}

// As in builder's expand_vars, substitute known build and earlier recipe
// variables. The shell inherits PATH at launch, outside this expansion map.
fn environment(
    recipe: &Recipe,
    step: &Step,
    own: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut vars = own.clone();
    for key in [
        "HGL_AI_BUILD_DIR",
        "HGL_AI_BUILD_ID",
        "HGL_AI_SRC",
        "TMPDIR",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
    ] {
        if let (false, Ok(value)) = (vars.contains_key(key), env::var(key)) {
            vars.insert(key.to_owned(), value);
        }
    }
    let reference = Regex::new(r"\$([a-zA-Z0-9_]+)|\$\{([a-zA-Z0-9_]+)\}")?;
    for (key, value) in recipe.env.iter().chain(&step.env) {
        ensure!(
            !matches!(
                key.as_str(),
                "HGL_AI_BUILD_DIR"
                    | "CARGO_NET_OFFLINE"
                    | "CARGO_TARGET_DIR"
                    | "CARGO_BUILD_BUILD_DIR"
                    | "TMPDIR"
            ),
            "reserved environment variable {key}"
        );
        let value = reference.replace_all(value, |m: &Captures<'_>| {
            let (_, [name]) = m.extract();
            vars.get(name).cloned().unwrap_or_else(|| m[0].to_owned())
        });
        vars.insert(key.clone(), value.into_owned());
    }
    Ok(vars)
}

// Match builder's local find_on_path in the runner's original working directory.
fn has_tool(name: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join(name).is_file()))
}

// What `cargo run` tells this program about its own package. A step that kept it would give
// build scripts that watch it (ring's) another environment than the test tiers have, and
// each would rebuild what the other built (#3322).
fn set_by_cargo_run(key: &str) -> bool {
    key.starts_with("CARGO_PKG_")
        || matches!(
            key,
            "CARGO" | "CARGO_MANIFEST_DIR" | "CARGO_MANIFEST_PATH" | "CARGO_MANIFEST_LINKS"
        )
}

/// The step's command in its directory. `own` are variables of this run, in place of its
/// environment's.
fn command(
    unit: &Path,
    recipe: &Recipe,
    step: &Step,
    script: &str,
    own: &BTreeMap<String, String>,
) -> Result<Command> {
    ensure!(
        step.cxx_cache.is_none()
            && step.cargo_group.is_none()
            && step.address_limit != Some(false)
            && step.macos_debug != Some(true),
        "unsupported cache, cargo group or sandbox option"
    );
    let cwd = fs::canonicalize(unit.join(&step.cwd)).context("step cwd")?;
    ensure!(cwd.starts_with(unit), "cwd outside unit");
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script]).current_dir(cwd);
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(set_by_cargo_run) {
            command.env_remove(key);
        }
    }
    command.envs(environment(recipe, step, own)?);
    Ok(command)
}

fn execute(
    unit: &Path,
    recipe: &Recipe,
    step: &Step,
    script: &str,
    passed: &BTreeSet<&str>,
) -> Result<()> {
    for need in step.needs() {
        match need {
            Need::Step(name) => ensure!(passed.contains(name.as_str()), "unavailable step {name}"),
            Need::Tool(name) => ensure!(has_tool(&name), "missing tool {name}"),
            other => bail!("unsupported prerequisite {other}"),
        }
    }
    let status = command(unit, recipe, step, script, &BTreeMap::new())?.status()?;
    ensure!(status.success(), "{status}");
    Ok(())
}

fn host() -> Result<(Platform, Arch)> {
    let platform = env::consts::OS
        .parse::<Platform>()
        .map_err(|_| anyhow::anyhow!("unsupported platform"))?;
    let arch = match env::consts::ARCH {
        "x86_64" => Arch::X86_64,
        "aarch64" => Arch::Aarch64,
        _ => bail!("unsupported architecture"),
    };
    Ok((platform, arch))
}

fn main() -> Result<()> {
    let unit = env::args().nth(1).context("expected unit")?;
    if unit == "--pack" {
        return pack::main(env::args().skip(2));
    }
    let snapshot = env::args_os().nth(2).context("missing recipe snapshot")?;
    let integration = snapshot == "integration.toml";
    let dir = if integration {
        // The checkout gate invokes the separate recipe from inside the unit.
        env::current_dir()?
    } else {
        Path::new("units").join(&unit)
    };
    ensure!(
        fs::symlink_metadata(&dir)?.is_dir(),
        "expected unit directory"
    );
    let dir = fs::canonicalize(dir)?;
    if unit == "builder" {
        paused::check(&dir)?;
    }
    let (platform, arch) = host()?;
    let text = fs::read_to_string(snapshot)?;
    let recipe = if integration {
        Recipe::parse_integration(&text)?
    } else {
        Recipe::parse(&text)?
    };
    ensure!(
        recipe.repo == "hgl-ai" && recipe.unit.as_deref() == Some(&unit),
        "wrong repo or unit"
    );
    ensure!(
        recipe.sources.is_empty() && recipe.git_dependencies.is_empty(),
        "unsupported dependency staging"
    );
    fs::create_dir(env::var_os("HGL_AI_BUILD_DIR").context("missing build directory")?)?;
    // Recipe::parse enforces unique names and backward edges. A prerequisite
    // excluded by platform, architecture or trigger cannot satisfy a dependency.
    let mut passed = BTreeSet::new();
    for step in &recipe.steps {
        let Some(script) = run_for(step, platform, arch) else {
            continue;
        };
        let label = format!("units/{unit}: {}", step.name);
        println!("v3-gate: {label}");
        execute(&dir, &recipe, step, script, &passed).context(label)?;
        passed.insert(step.name.as_str());
    }
    if integration {
        ensure!(
            passed.contains("pack") && passed.contains("integration"),
            "integration.toml must run both pack and integration on this host"
        );
    }
    ensure!(!passed.is_empty(), "no applicable steps");
    Ok(())
}
