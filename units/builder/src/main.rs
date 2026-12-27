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
fn main() -> anyhow::Result<()> {
    use hgl_ai_builder::windows::{job, prepared};
    use std::{env, path::Path};
    anyhow::ensure!(
        cfg!(all(target_arch = "x86_64", target_env = "msvc")),
        "builder requires Windows x64 MSVC"
    );
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [command, action, flag, root, tree] = args.as_slice()
        && command == "builder"
        && action == "serve"
    {
        return prepared::serve(Path::new(root), flag, tree);
    }
    if let [command, tree, source, head] = args.as_slice()
        && command == "__fetch-revision"
    {
        prepared::await_assignment()?;
        return hgl_ai_builder::revision::checkout(Path::new(tree), source, head);
    }
    if let [command, root, tree, id, step] = args.as_slice()
        && (command == "__prepared-owner" || command == "__fetch-owner")
    {
        return prepared::own(Path::new(root), tree, id, step, command == "__fetch-owner");
    }
    if let [command, tree] = args.as_slice()
        && command == "__checkout-guard"
    {
        return job::supervise(Path::new(tree));
    }
    let usage = "usage: hgl-ai-builder build-one TREE STEP | builder serve --prepared ROOT TREE | builder serve --fetch ROOT SOURCE";
    let [command, tree, name] = args.as_slice() else {
        anyhow::bail!(usage);
    };
    let name = name.to_str().ok_or_else(|| anyhow::anyhow!(usage))?;
    let tree = Path::new(tree);
    if command == "__prepared-step" {
        prepared::await_assignment()?;
    } else {
        anyhow::ensure!(command == "build-one", usage);
        job::contain_build_one(tree)?;
    }
    std::process::exit(
        hgl_ai_builder::windows::run_in_job(tree, name)?
            .code()
            .unwrap_or(1),
    )
}
