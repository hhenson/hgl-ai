//! PowerShell payload shared by SSH and a single local step on a prepared tree.
use crate::{Recipe, RecipeError, build::Platform, recipe::expand_vars};
pub use hgl_ai_kit::powershell::encode_ps;
pub(crate) use hgl_ai_kit::powershell::step_script;
use std::{path::Path, process::Command};

pub(crate) fn select<'a>(recipe: &'a Recipe, name: &str) -> Result<&'a crate::Step, RecipeError> {
    let steps = recipe.plan(Platform::Windows, Some(&[name.to_owned()]))?;
    let step = steps[0]; // plan validates the name and parse rejects duplicates.
    if !step.on_arch(Some("x86_64")) {
        return Err(RecipeError::Invalid(format!(
            "step {name:?} does not run on x86_64"
        )));
    }
    // A leading backslash would replace the tree even on the same drive.
    if step.cwd.starts_with('\\') {
        return Err(RecipeError::Invalid(
            "cwd must stay inside the checkout".into(),
        ));
    }
    Ok(step)
}

/// Plan one Windows x64 step. The caller supplies a trusted tree with its
/// prerequisites already staged. Compile width is capped at eight jobs or
/// the recipe's smaller limit.
pub fn plan(tree: &Path, text: &str, name: &str) -> Result<Command, RecipeError> {
    plan_with_jobs(tree, text, name, DEFAULT_STEP_JOBS)
}

pub(crate) const DEFAULT_STEP_JOBS: usize = 8;

pub(crate) fn plan_with_jobs(
    tree: &Path,
    text: &str,
    name: &str,
    host_jobs: usize,
) -> Result<Command, RecipeError> {
    let recipe = Recipe::parse(text).map_err(RecipeError::told)?;
    let step = select(&recipe, name)?;
    let run = step
        .run_for(Platform::Windows)
        .expect("planned Windows step");
    let mut env = Vec::new();
    for (key, value) in recipe.env.iter().chain(&step.env) {
        env.push((key.clone(), expand_vars(value, &env)));
    }
    let jobs = step
        .jobs
        .or(step.min_jobs)
        .map_or(host_jobs, |jobs| host_jobs.min(jobs as usize));
    crate::step_width::bound_windows_jobs(jobs, &mut env);
    let mut cmd = Command::new("powershell.exe");
    cmd.current_dir(tree.join(&step.cwd))
        .envs(env)
        .args(hgl_ai_kit::powershell::ARGS)
        .arg(encode_ps(&step_script(run)));
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECIPE: &str = r#"
repo = "sample"
env = { FIRST = "it's $unknown", SECOND = "base" }
[[step]]
name = "other"
run = "exit 3"
[[step]]
name = "compile"
cwd = "crate dir"
env = { SECOND = "${FIRST} & more" }
run.default = "exit 4"
run.windows = "cargo build"
"#;

    #[test]
    fn plans_the_named_script_with_literal_arguments_and_step_overrides() {
        let tree = Path::new("prepared tree");
        let cmd = plan(tree, RECIPE, "compile").unwrap();
        assert_eq!(cmd.get_current_dir().unwrap(), tree.join("crate dir"));
        assert_eq!(cmd.get_program(), "powershell.exe");
        let args = cmd.get_args().collect::<Vec<_>>();
        assert_eq!(args[args.len() - 2], "-EncodedCommand");
        assert_eq!(
            args[args.len() - 1],
            std::ffi::OsStr::new(&encode_ps(&step_script("cargo build")))
        );
        let env = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_str().unwrap()))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(env["FIRST"], "it's $unknown");
        assert_eq!(env["SECOND"], "it's $unknown & more");
    }

    #[test]
    fn plans_compile_width_after_recipe_and_step_environment() {
        let recipe = r#"
repo = "sample"
[[step]]
name = "compile"
run.windows = "cargo build"
"#;
        for (extra, host_jobs, expected) in [
            ("jobs = 4", 8, ["4", "4", "4"]),
            ("jobs = 12", 8, ["8", "8", "8"]),
            (
                "jobs = 4\nenv = { CMAKE_BUILD_PARALLEL_LEVEL = '2' }",
                8,
                ["4", "4", "2"],
            ),
            ("min_jobs = 2\nmemory_per_job_mib = 512", 8, ["2", "2", "2"]),
            ("", 8, ["8", "8", "8"]),
            ("", 3, ["3", "3", "3"]),
        ] {
            let cmd = plan_with_jobs(
                Path::new("tree"),
                &format!("{recipe}{extra}"),
                "compile",
                host_jobs,
            )
            .unwrap();
            let env = cmd.get_envs().collect::<std::collections::BTreeMap<_, _>>();
            for (key, value) in [
                "CARGO_BUILD_JOBS",
                "RUST_TEST_THREADS",
                "CMAKE_BUILD_PARALLEL_LEVEL",
            ]
            .into_iter()
            .zip(expected)
            {
                assert_eq!(
                    env[std::ffi::OsStr::new(key)],
                    Some(std::ffi::OsStr::new(value))
                );
            }
        }
    }

    #[test]
    fn rejects_missing_or_ineligible_steps_and_rooted_workdirs() {
        let tree = Path::new("tree");
        assert!(matches!(
            plan(tree, RECIPE, "missing"),
            Err(RecipeError::MissingStep(_))
        ));
        for extra in ["platforms = ['linux']", "arch = ['aarch64']"] {
            assert!(plan(tree, &format!("{RECIPE}\n{extra}"), "compile").is_err());
        }
        let rooted = RECIPE.replace("\"crate dir\"", r"'\elsewhere'");
        assert!(plan(tree, &rooted, "compile").is_err());
    }
}
