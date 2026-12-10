//! Role image tooling: the Podman build and its checks, the artifact lock and the
//! filtered build context (hgl-ai#1447).

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};

mod artifacts;
mod build;
mod builder_test;
mod context;
mod snapshot;
mod verify;

#[derive(Subcommand)]
pub(crate) enum ImageCommand {
    /// Build and check the selected Podman images on a native Linux runner.
    Build {
        role: build::Target,
        #[arg(long)]
        artifact_lock: Option<PathBuf>,
    },
    /// Print the pinned NATS asset for CI as name=, url= and sha256= lines.
    Nats {
        platform: NatsPlatform,
        #[arg(long)]
        artifact_lock: Option<PathBuf>,
    },
    /// Print the lock's image platforms as a platforms= JSON line.
    Platforms {
        #[arg(long)]
        artifact_lock: Option<PathBuf>,
    },
    /// Build hgl-ai from the role image's filtered container context.
    Context {
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Check that the Ubuntu snapshot serves every apt pin of the lock's platforms.
    /// Exit 1: a pin is missing; 2: the snapshot is unreachable (infrastructure).
    CheckSnapshot {
        #[arg(long)]
        artifact_lock: Option<PathBuf>,
        /// Check this snapshot (YYYYMMDDTHHMMSSZ) in place of the lock's.
        #[arg(long)]
        snapshot: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum NatsPlatform {
    #[value(name = "linux-amd64")]
    LinuxAmd64,
    #[value(name = "linux-arm64")]
    LinuxArm64,
    #[value(name = "darwin-amd64")]
    DarwinAmd64,
    #[value(name = "darwin-arm64")]
    DarwinArm64,
}

impl NatsPlatform {
    fn name(self) -> &'static str {
        match self {
            Self::LinuxAmd64 => "linux-amd64",
            Self::LinuxArm64 => "linux-arm64",
            Self::DarwinAmd64 => "darwin-amd64",
            Self::DarwinArm64 => "darwin-arm64",
        }
    }
}

pub(crate) fn run(root: &Path, command: ImageCommand) -> Result<u8> {
    let lock = |path: Option<PathBuf>| path.unwrap_or_else(|| root.join(build::LOCK));
    match command {
        ImageCommand::Build {
            role,
            artifact_lock,
        } => {
            let native = (std::env::consts::OS, std::env::consts::ARCH);
            build::run(&mut Podman, root, role, &lock(artifact_lock), native)?;
        }
        ImageCommand::Nats {
            platform,
            artifact_lock,
        } => {
            let (lock, sources) = artifacts::load(&lock(artifact_lock))?;
            let release = artifacts::nats(&lock, &sources, platform.name())?;
            println!(
                "name={}\nurl={}\nsha256={}",
                release.name, release.url, release.sha256
            );
        }
        ImageCommand::Platforms { artifact_lock } => {
            let (lock, _) = artifacts::load(&lock(artifact_lock))?;
            println!("platforms={}", serde_json::to_string(&lock.platforms)?);
        }
        ImageCommand::Context { root: path } => {
            context::run(&path.unwrap_or_else(|| root.to_owned()))?;
        }
        ImageCommand::CheckSnapshot {
            artifact_lock,
            snapshot,
        } => {
            return snapshot::run(
                &lock(artifact_lock),
                snapshot.as_deref(),
                &mut snapshot::curl,
            );
        }
    }
    Ok(0)
}

/// A finished `podman` command.
pub(crate) struct Captured {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// The Podman calls of a build, so tests can record them without a container runtime.
pub(crate) trait Runtime {
    /// Run with inherited output in `cwd`; fail on a non-zero exit.
    fn stream(&mut self, args: &[String], cwd: &Path) -> Result<()>;
    /// Run with `stdin`, capturing output whatever the exit status.
    fn capture(&mut self, args: &[String], stdin: Option<&str>) -> Result<Captured>;

    /// The trimmed standard output of a command that must succeed.
    fn output(&mut self, args: &[String], stdin: Option<&str>) -> Result<String> {
        let done = self.capture(args, stdin)?;
        if done.code != Some(0) {
            bail!(
                "podman {} failed ({}): {}",
                args.first().map_or("", String::as_str),
                done.code
                    .map_or_else(|| "signal".to_owned(), |c| format!("exit {c}")),
                done.stderr.trim_end()
            );
        }
        Ok(done.stdout.trim().to_owned())
    }
}

struct Podman;

impl Runtime for Podman {
    fn stream(&mut self, args: &[String], cwd: &Path) -> Result<()> {
        let status = Command::new("podman")
            .args(args)
            .current_dir(cwd)
            .status()
            .context("start podman")?;
        if !status.success() {
            bail!(
                "podman {} failed: {status}",
                args.first().map_or("", String::as_str)
            );
        }
        Ok(())
    }

    fn capture(&mut self, args: &[String], stdin: Option<&str>) -> Result<Captured> {
        let mut child = Command::new("podman")
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("start podman")?;
        if let Some(input) = stdin {
            let mut pipe = child.stdin.take().context("podman stdin")?;
            let input = input.to_owned();
            // Write from a thread so a large input cannot block against unread output.
            let writer = std::thread::spawn(move || pipe.write_all(input.as_bytes()));
            let output = child.wait_with_output().context("wait for podman")?;
            writer
                .join()
                .map_err(|_| anyhow::anyhow!("podman stdin writer panicked"))?
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .context("write podman stdin")?;
            return Ok(captured(output));
        }
        Ok(captured(
            child.wait_with_output().context("wait for podman")?,
        ))
    }
}

fn captured(output: std::process::Output) -> Captured {
    Captured {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Quote one word for a POSIX shell.
pub(crate) fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

pub(crate) fn strings<const N: usize>(args: [&str; N]) -> Vec<String> {
    args.iter().map(|&a| a.to_owned()).collect()
}
