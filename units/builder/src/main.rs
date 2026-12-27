#[cfg(unix)]
use std::process::ExitCode;
#[cfg(unix)]
fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__remote-helper")) {
        std::process::exit(hgl_ai_builder::cap::remote_helper::main(
            std::env::args_os().skip(2),
        ));
    }
    hgl_ai_kit::command::main(&hgl_ai_builder::cli::Build)
}

#[cfg(windows)]
mod job;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::{env, fs, path::Path};
    anyhow::ensure!(
        cfg!(all(target_arch = "x86_64", target_env = "msvc")),
        "build-one requires Windows x64 MSVC"
    );
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "usage: hgl-ai-builder build-one TREE STEP";
    let [command, tree, name] = args.as_slice() else {
        anyhow::bail!(usage);
    };
    anyhow::ensure!(command == "build-one", usage);
    let tree = Path::new(tree);
    let recipe = fs::read_to_string(tree.join("recipe.toml"))?;
    let mut cmd = hgl_ai_builder::powershell::plan(
        tree,
        &recipe,
        name.to_str().ok_or_else(|| anyhow::anyhow!(usage))?,
    )?;
    job::contain_build_one()?;
    std::process::exit(cmd.status()?.code().unwrap_or(1))
}
