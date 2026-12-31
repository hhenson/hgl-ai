//! A unit without a service in its protected directory (hgl-ai#7287). Each file of the login
//! that held its program becomes a launcher of the one that root and deploy's helper alone can
//! write, so a roll needs nothing of the login: the next call has the new version.
use super::*;
use crate::{
    client::Settings,
    sys::{Cmd, System, shell_quote},
};
use hgl_ai_kit::hub::new_id;
use serde_json::Value;

/// By which a launcher is told from a program.
const HEAD: &str = "#!/bin/sh\n# Written by hgl-ai install pair\n";

/// What the login has in the place of the staged program.
fn text(host: &Host, unit: &Unit) -> Result<String> {
    let word = |path: &Path| Ok::<_, anyhow::Error>(shell_quote(path.to_str().context("path")?));
    // It looks for the other commands beside its own program, unless it is told where.
    let root = match unit.name.as_str() {
        "cli" => format!(
            "[ -n \"${{HGL_AI_ROOT-}}\" ] || HGL_AI_ROOT={}\nexport HGL_AI_ROOT\n",
            word(&host.commands())?
        ),
        _ => String::new(),
    };
    let program = word(&unit.program)?;
    Ok(format!("{HEAD}set -eu\n{root}exec {program} \"$@\"\n"))
}

fn launches(file: &Path) -> Result<bool> {
    let bytes = installed_program(file).with_context(|| file.display().to_string())?;
    Ok(bytes.starts_with(HEAD.as_bytes()))
}

/// A launcher of `name`, if this login starts it from its place. Also while a move is cut off.
pub fn launcher(host: &Host, settings: &Settings, name: &str) -> Result<Option<PathBuf>> {
    if !COMMANDS.contains(&name) {
        return Ok(None);
    }
    for file in settings.copies(host, name) {
        if launches(&file)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// The host file that deploy's agent gives a program which it asks for its health.
fn host_file(host: &Host) -> PathBuf {
    let agent = host.base.join(format!("services/{AGENT}.toml"));
    if there(agent.clone()) {
        agent
    } else {
        host.file.clone()
    }
}

pub(super) fn ask_health(host: &Host, program: &Path) -> Result<Output> {
    let cmd = Cmd::new(program.to_str().context("program path")?)
        .args(["--json", "health"])
        .env("PATH", host.service_path())
        .env("HOME", host.home.display().to_string())
        .env("HGL_AI_HOST_FILE", host_file(host).display().to_string())
        .bounded_output(1 << 20);
    Ok(host.system().run(&cmd)?)
}

/// By the staged cap, for a turn of a seat and for a step of the builder. A shell says 126 of a
/// program that it may not start.
pub(super) fn start_confined(host: &Host, program: &Path) -> Result<bool> {
    let settings = host.settings()?;
    if !settings.program.contains_key("cap") {
        return Ok(true);
    }
    let dir = host.base.join(format!(".check-{}", new_id()));
    host.managed.mkdir(&dir)?;
    let run = || -> Result<bool> {
        for profile in ["seat", "build"] {
            let cmd = host.command(&settings, "cap")?.args([
                "cap",
                "2G",
                "--time",
                &settings.limits.cap_time(),
                "--profile",
                profile,
                "--writable",
                dir.to_str().context("scratch path")?,
                "--",
                "/bin/sh",
                "-c",
                "\"$1\" --json health >/dev/null 2>&1; [ $? -ne 126 ] || { echo no; exit 0; }; echo yes",
                "check",
                program.to_str().context("program path")?,
            ]);
            let out = host.system().run(&cmd)?;
            match out.stdout.as_str() {
                "yes\n" if out.ok() => (),
                "no\n" if out.ok() => return Ok(false),
                _ => anyhow::bail!("the staged cap cannot run a check with the profile {profile}"),
            }
        }
        Ok(true)
    };
    let result = run();
    fs::remove_dir_all(&dir)?;
    result
}

/// Whether deploy's agent would keep a version that answers so. If not, why.
fn healthy(name: &str, out: &Output) -> Result<()> {
    let said: Value = serde_json::from_str(&out.stdout).unwrap_or_default();
    ensure!(
        crate::reader::accepts("health.v1", &said)
            && (said["unit"].is_null() || said["unit"] == name),
        "it gives no health report"
    );
    let checks = said["checks"].as_array().into_iter().flatten();
    let failed: Vec<_> = checks
        .filter(|check| check["level"] == "fail")
        .map(|check| {
            let of = |key| check[key].as_str().unwrap_or_default();
            format!("{}: {}", of("name"), of("detail"))
        })
        .collect();
    ensure!(failed.is_empty(), "{}", failed.join(", "));
    ensure!(out.ok(), "its health command failed");
    Ok(())
}

/// The program in its place does what a roll and a turn will ask of it.
fn works(unit: &Unit, host: &Host, io: &impl Io) -> Result<()> {
    let name = &unit.name;
    ready(unit, io, |_| String::new())?;
    healthy(name, &io.health(host, &unit.program)?).with_context(|| {
        format!(
            "deploy's agent would put each version of {name} back, as it asks {} for its health \
             with {}. {name} stays where it is",
            unit.program.display(),
            host_file(host).display()
        )
    })?;
    ensure!(
        io.confined(host, &unit.program)?,
        "the staged cap does not let a confined turn or step start {}, so {name} stays where it \
         is. Stage a cap that does first",
        unit.program.display()
    );
    Ok(())
}

/// A pending sign-in has asked the adaptor that is there now what it can do.
fn no_sign_in(host: &Host, name: &str) -> Result<Option<crate::files::DirectoryLock>> {
    match name.strip_prefix("seat-") {
        Some(runtime) => crate::logins::no_sign_in_by(host, runtime),
        None => Ok(None),
    }
}

/// Start `unit` from its place, or end a move that was cut off.
pub(super) fn switch(
    unit: &Unit,
    host: &mut Host,
    release: Option<&str>,
    io: &impl Io,
) -> Result<()> {
    let name = &unit.name;
    let text = text(host, unit)?;
    let mut launched = 0;
    let mut same = true;
    for file in &unit.copies {
        launched += usize::from(launches(file)?);
        same &= installed_program(file)? == text.as_bytes();
    }
    let whole = host.whole(&host.settings()?).is_ok();
    if same && whole {
        // A run that was cut off at its very end is repeated as it was.
        let now = unit.installed(io)?;
        ensure!(
            release.is_none_or(|release| release == now),
            "{name} runs from its place already, with {now}. Deploy rolls its program"
        );
        report!("{name} runs from its place already");
        return ready(unit, io, |_| String::new());
    }
    if launched < unit.copies.len() {
        unit.unserved(host, io, "until it runs from its place")?;
    }
    if launched == 0 {
        unit.mend(io)?;
        if let Some(newer) = unit.wanted(io, release)? {
            unit.fill(io, &newer)?;
        }
    } else {
        unit.same_release(io, release)?;
    }
    works(unit, host, io)?;
    let _held = no_sign_in(host, name)?;
    host.put_launchers(&unit.copies, &text)?;
    report!("{name} runs from {}", unit.program.display());
    report!("next: give {name} to deploy's agent, in [deploy.agent.units.{name}], and restart it");
    Ok(())
}

/// Give the login the program that `unit` has now, in the place of its launchers.
pub(super) fn back(unit: &Unit, host: &mut Host, io: &impl Io) -> Result<()> {
    let name = &unit.name;
    let settings = host.settings()?;
    ensure!(
        launcher(host, &settings, name)?.is_some() || host.whole(&settings).is_err(),
        "{name} does not run from its place here"
    );
    unit.unserved(host, io, "first")?;
    let release = unit.installed(io)?;
    let program = fs::read(&unit.program)?;
    let _held = no_sign_in(host, name)?;
    host.adopt_program(&unit.copies, &unit.program, &digest(&program))?;
    report!("{name} runs from this login again, with {release}");
    Ok(())
}

crate::integration_items!("src_pair_command.rs");
