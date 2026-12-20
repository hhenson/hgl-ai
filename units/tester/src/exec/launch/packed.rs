//! Trusted launcher inside cap. Only this process writes execution evidence
//! on stderr. Each child inherits the bounded output pipe on both streams.
use std::{
    collections::BTreeMap,
    io,
    os::{fd::AsFd, unix::process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

pub const ARG: &str = "--tester-exec-packed";
pub(super) const EXIT: &str = "tester-packed-exit=";

fn executable() -> io::Result<PathBuf> {
    #[cfg(test)]
    {
        // Cargo builds the binary alongside the integration targets. In
        // the packed layout it lives in bin/ next to the tests/ directory.
        let installed = Path::new("bin/hgl-ai-tester");
        if installed.is_file() {
            return installed.canonicalize();
        }
        let exe = std::env::current_exe()?;
        Ok(exe
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| io::Error::other("missing tester binary"))?
            .join("hgl-ai-tester"))
    }
    #[cfg(not(test))]
    std::env::current_exe()
}

pub(crate) fn command(
    cwd: &Path,
    script: &str,
    env: &BTreeMap<String, String>,
) -> io::Result<Command> {
    if env
        .keys()
        .any(|k| k.starts_with('-') || k.contains('=') || k.is_empty())
    {
        return Err(io::Error::other("invalid test variable"));
    }
    let mut cmd = Command::new(executable()?);
    cmd.current_dir(cwd)
        .arg(ARG)
        .arg(script)
        .arg(serde_json::to_string(env)?);
    Ok(cmd)
}

fn execute() -> io::Result<u8> {
    let mut args = std::env::args().skip(2);
    let script = args
        .next()
        .ok_or_else(|| io::Error::other("missing command"))?;
    let env: BTreeMap<String, String> = serde_json::from_str(
        &args
            .next()
            .ok_or_else(|| io::Error::other("missing environment"))?,
    )?;
    let mut cwd = std::env::current_dir()?;
    for command in super::super::local::packed_command(&script)? {
        let program = match command[0].as_str() {
            "cd" => {
                cwd.push(&command[1]);
                if !cwd.is_dir() {
                    return Err(io::Error::other("missing suite directory"));
                }
                continue;
            }
            "tar" => PathBuf::from("/usr/bin/tar"),
            path => cwd.join(path),
        };
        let status = Command::new(program)
            .args(&command[1..])
            .current_dir(&cwd)
            .env_clear()
            .envs(&env)
            .env(
                crate::container::NONCE_ENV,
                std::env::var_os(crate::container::NONCE_ENV).unwrap_or_default(),
            )
            .stderr(Stdio::from(io::stdout().as_fd().try_clone_to_owned()?))
            .status()?;
        if !status.success() {
            if command[0] == "tar" {
                return Err(io::Error::other("could not unpack tests"));
            }
            return Ok(status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
                as u8);
        }
    }
    Ok(0)
}

pub fn run() -> ExitCode {
    match execute() {
        Ok(code) => {
            eprintln!("{EXIT}{code}");
            ExitCode::from(code)
        }
        Err(_) => ExitCode::from(125),
    }
}
