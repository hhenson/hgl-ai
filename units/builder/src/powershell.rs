//! PowerShell payload shared by SSH and a single local step on a prepared tree.
use crate::{Recipe, RecipeError, build::Platform, recipe::expand_vars};
use base64::Engine as _;
use std::{path::Path, process::Command};

/// PowerShell's `-EncodedCommand`: base64 of the script in UTF-16LE.
pub fn encode_ps(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

/// Preserve a native program's status, and fail on a failed cmdlet too.
pub(crate) fn step_script(run: &str) -> String {
    format!(
        "$global:LASTEXITCODE = 0\n{run}\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }} }}\nexit $LASTEXITCODE"
    )
}

/// Plan one Windows x64 step. The caller supplies a trusted tree with its
/// prerequisites already staged. No checkout, service or cap is involved.
pub fn plan(tree: &Path, text: &str, name: &str) -> Result<Command, RecipeError> {
    let recipe = Recipe::parse(text).map_err(RecipeError::told)?;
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
    let run = step
        .run_for(Platform::Windows)
        .expect("planned Windows step");
    let mut env = Vec::new();
    for (key, value) in recipe.env.iter().chain(&step.env) {
        env.push((key.clone(), expand_vars(value, &env)));
    }
    let mut cmd = Command::new("powershell.exe");
    cmd.current_dir(tree.join(&step.cwd))
        .envs(env)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ])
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
