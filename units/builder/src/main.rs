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
    hgl_ai_kit::log::init("warn");
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [command, action] = args.as_slice()
        && command == "builder"
        && action == "prepare-rollback"
    {
        return prepared::hub::prepare_rollback();
    }
    if let [command, action, options @ ..] = args.as_slice()
        && command == "builder"
        && action == "serve"
    {
        match options {
            [] => return prepared::hub::serve(None),
            [flag] if flag == "--service" => {
                return Ok(hgl_ai_kit::service::scm::dispatch(|stop| {
                    prepared::hub::serve(Some(stop))
                })?);
            }
            [flag, root, tree] => return prepared::serve(Path::new(root), flag, tree),
            _ => {}
        }
    }
    if let [command, tree, source, head, unit, version] = args.as_slice()
        && command == "__fetch-revision"
    {
        use std::io::Write;
        hgl_ai_kit::windows::job::await_assignment()?;
        let value = hgl_ai_builder::revision::checkout_unit(
            Path::new(tree),
            source,
            head,
            unit.to_str()
                .ok_or_else(|| anyhow::anyhow!("invalid unit"))?,
        )?;
        std::fs::File::create_new(version)?.write_all(value.as_bytes())?;
        return Ok(());
    }
    if let [command, root, source, id, head, repo, unit, jobs, drain] = args.as_slice()
        && command == "__fetch-owner"
    {
        let name = |s: &std::ffi::OsString| {
            s.to_str()
                .map(String::from)
                .ok_or_else(|| anyhow::anyhow!("invalid name"))
        };
        let jobs = name(jobs)?.parse::<std::num::NonZeroU32>()?;
        let drain = name(drain)?.parse()?;
        return prepared::own(
            Path::new(root),
            source,
            id,
            head,
            true,
            Some(prepared::HubRun {
                repo: &name(repo)?,
                unit: &name(unit)?,
                step_jobs: jobs.get() as usize,
                drain,
            }),
        );
    }
    if let [command, tree, source, head] = args.as_slice()
        && command == "__fetch-revision"
    {
        hgl_ai_kit::windows::job::await_assignment()?;
        return hgl_ai_builder::revision::checkout(Path::new(tree), source, head);
    }
    if let [command, root, tree, id, step] = args.as_slice()
        && (command == "__prepared-owner" || command == "__fetch-owner")
    {
        return prepared::own(
            Path::new(root),
            tree,
            id,
            step,
            command == "__fetch-owner",
            None,
        );
    }
    let usage = "usage: hgl-ai-builder build-one TREE STEP | builder prepare-rollback | builder serve [--service] | builder serve --prepared ROOT TREE | builder serve --fetch ROOT SOURCE";
    if let [command, tree, name, jobs] = args.as_slice()
        && command == "__prepared-step"
    {
        let name = name.to_str().ok_or_else(|| anyhow::anyhow!(usage))?;
        let jobs = jobs.to_str().ok_or_else(|| anyhow::anyhow!(usage))?;
        let jobs = jobs.parse::<std::num::NonZeroUsize>()?;
        hgl_ai_kit::windows::job::await_assignment()?;
        std::process::exit(
            hgl_ai_builder::windows::run_in_job(Path::new(tree), name, Some(jobs))?
                .code()
                .unwrap_or(1),
        );
    }
    let [command, tree, name] = args.as_slice() else {
        anyhow::bail!(usage);
    };
    let name = name.to_str().ok_or_else(|| anyhow::anyhow!(usage))?;
    let tree = Path::new(tree);
    if command == "__checkout-guard" {
        return job::supervise(tree, name);
    }
    anyhow::ensure!(command == "build-one", usage);
    job::contain_build_one(tree, name)?;
    std::process::exit(
        hgl_ai_builder::windows::run_in_job(tree, name, None)?
            .code()
            .unwrap_or(1),
    )
}
