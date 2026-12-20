//! Temporary full-PR plan for one already selected unit (#2653). The enclosing
//! offline v3 step owns scheduling and limits. No fetch, artifact tester or upload.
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use hgl_ai_checks::recipe::{Arch, Need, Platform, Recipe, Run, Step, StepTrigger};
use regex::{Captures, Regex};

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
// variables. Never interpret a value as shell source.
fn environment(recipe: &Recipe, step: &Step) -> Result<BTreeMap<String, String>> {
    let mut vars = BTreeMap::new();
    for key in [
        "HGL_AI_BUILD_DIR",
        "HGL_AI_BUILD_ID",
        "HGL_AI_SRC",
        "TMPDIR",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
    ] {
        if let Ok(value) = env::var(key) {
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

fn execute(recipe: &Recipe, step: &Step, script: &str, passed: &BTreeSet<&str>) -> Result<()> {
    ensure!(
        step.cxx_cache.is_none()
            && step.cargo_group.is_none()
            && step.address_limit != Some(false)
            && step.macos_debug != Some(true),
        "unsupported cache, cargo group or sandbox option"
    );
    let cwd = fs::canonicalize(&step.cwd).context("step cwd")?;
    ensure!(cwd.starts_with(env::current_dir()?), "cwd outside unit");
    let vars = environment(recipe, step)?;
    let shell = || {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").current_dir(&cwd).envs(&vars);
        cmd
    };
    let path = vars
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| env::var_os("PATH"))
        .unwrap_or_default();
    for need in step.needs() {
        match need {
            Need::Step(name) => ensure!(passed.contains(name.as_str()), "unavailable step {name}"),
            Need::Tool(name) => ensure!(
                // Test executable files from the step cwd, including relative
                // and empty PATH entries. Shell keywords and builtins don't count.
                shell()
                    .args([
                        r#"for f do [ -f "$f" ] && [ -x "$f" ] && exit 0; done; exit 1"#,
                        "sh"
                    ])
                    .args(env::split_paths(&path).map(|dir| dir.join(&name)))
                    .status()?
                    .success(),
                "missing tool {name}"
            ),
            other => bail!("unsupported prerequisite {other}"),
        }
    }
    let status = shell().arg(script).status()?;
    ensure!(status.success(), "{status}");
    Ok(())
}

fn main() -> Result<()> {
    let unit = env::args().nth(1).context("expected unit")?;
    let dir = Path::new("units").join(&unit);
    ensure!(
        fs::symlink_metadata(&dir)?.is_dir(),
        "expected unit directory"
    );
    env::set_current_dir(dir)?;
    let platform = env::consts::OS
        .parse::<Platform>()
        .map_err(|_| anyhow::anyhow!("unsupported platform"))?;
    let arch = match env::consts::ARCH {
        "x86_64" => Arch::X86_64,
        "aarch64" => Arch::Aarch64,
        _ => bail!("unsupported architecture"),
    };
    let snapshot = env::args_os().nth(2).context("missing recipe snapshot")?;
    let recipe = Recipe::parse(&fs::read_to_string(snapshot)?)?;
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
        execute(&recipe, step, script, &passed).context(label)?;
        passed.insert(step.name.as_str());
    }
    ensure!(!passed.is_empty(), "no applicable steps");
    Ok(())
}
