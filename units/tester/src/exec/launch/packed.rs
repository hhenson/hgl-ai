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

#[cfg(test)]
fn cargo_binary(exe: &Path, split: Option<(&Path, &Path)>) -> io::Result<PathBuf> {
    // The test harness lives in Cargo's intermediates, either under deps/
    // or deeper in a per-package output directory. Only the target triple
    // (when present) and profile are shared with the final binary.
    let profile = exe
        .ancestors()
        .find(|p| {
            matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("deps" | "build")
            )
        })
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("missing Cargo profile directory"))?;
    let dir = match split {
        Some((build, target)) => {
            target.join(profile.strip_prefix(build).map_err(io::Error::other)?)
        }
        None => profile.to_owned(),
    };
    dir.join("hgl-ai-tester").canonicalize()
}

fn executable() -> io::Result<PathBuf> {
    #[cfg(test)]
    {
        // Cargo builds the binary alongside the integration targets. In
        // the packed layout it lives in bin/ next to the tests/ directory.
        let installed = Path::new("bin/hgl-ai-tester");
        if installed.is_file() {
            return installed.canonicalize();
        }
        let exe = std::env::current_exe()?.canonicalize()?;
        if let Some(build) = std::env::var_os("CARGO_BUILD_BUILD_DIR") {
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map_or_else(|| PathBuf::from("target"), PathBuf::from);
            cargo_binary(&exe, Some((&PathBuf::from(build).canonicalize()?, &target)))
        } else {
            cargo_binary(&exe, None)
        }
    }
    #[cfg(not(test))]
    std::env::current_exe()
}

#[test]
fn split_cargo_outputs_use_the_matching_target_and_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let build = root.join("intermediates");
    let target = root.join("target");
    for (profile, harness) in [
        ("debug", "deps/test-hash"),
        ("release", "build/tester/hash/out/test-hash"),
        ("triple/debug", "build/tester/hash/out/test-hash"),
    ] {
        let binary = target.join(profile).join("hgl-ai-tester");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, []).unwrap();
        let exe = Path::new(profile).join(harness);
        assert_eq!(
            cargo_binary(&build.join(&exe), Some((&build, &target))).unwrap(),
            binary
        );
        assert_eq!(cargo_binary(&target.join(&exe), None).unwrap(), binary);
    }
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
    use std::io::{Read, Write};
    // This helper only runs once cap has installed its signal handlers.
    // Wait for the owner to authorize the pack before launching any child.
    io::stdout().write_all(b"R")?;
    io::stdout().flush()?;
    let mut start = [0; 4];
    io::stdin().read_exact(&mut start)?;
    if &start != b"run\n" {
        return Err(io::Error::other("missing test permit"));
    }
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
            .stdin(Stdio::null())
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
