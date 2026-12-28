//! Cargo state for local checks (#6517). Tree retains its own tmp directory
//! across turns and removes it with the task. Only build is copied to a gate.
use crate::{
    Env,
    limits::{CARGO_BUILD_JOBS, Limits, RUST_TEST_THREADS},
};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsStr,
    fs::DirBuilder,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use tokio::process::Command;

// The turn holds the tree exclusively and its previous run has been reaped.
// Check each component before creating the next. No grant includes a parent
// of either cache, so the author cannot replace the roots between turns.
fn directory(path: &Path, device: u64) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("cannot inspect author Cargo directory {name}"))?;
    ensure!(
        meta.is_dir(),
        "author Cargo requires a real directory at {name} (no links)"
    );
    ensure!(
        meta.dev() == device,
        "author Cargo directory {name} is on a different filesystem from the task"
    );
    Ok(())
}

fn child(parent: &Path, name: &str, device: u64) -> Result<PathBuf> {
    let path = parent.join(name);
    match DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => anyhow::bail!("cannot create author Cargo directory {name}: {e}"),
    }
    directory(&path, device)?;
    Ok(path)
}

pub(super) fn grant(
    cmd: &mut Command,
    env: &Env,
    limits: &Limits,
    task: &Path,
    checkout: &Path,
) -> Result<()> {
    // Checkout::open gives us the canonical task tree. Do not guess a
    // location for a detached checkout or fall back to the host's scratch.
    ensure!(
        checkout == task.join("src"),
        "author Cargo requires the checkout in the task's src directory"
    );
    let temporary = env
        .get(OsStr::new("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .canonicalize()
        .context("cannot check the host temporary directory for author Cargo")?;
    let root = task.join("tmp/author-cargo");
    ensure!(
        !root.starts_with(&temporary) && !temporary.starts_with(&root),
        "author Cargo storage overlaps the host temporary directory"
    );
    let place = task
        .symlink_metadata()
        .context("cannot inspect the author task directory")?;
    ensure!(
        place.is_dir(),
        "author Cargo requires a real task directory"
    );
    let device = place.dev();
    directory(checkout, device)?;
    let tmp = child(task, "tmp", device)?;
    let root = child(&tmp, "author-cargo", device)?;
    let home = child(&root, "home", device)?;
    let target = child(&root, "target", device)?;

    // The adaptors normally add the login's Cargo binaries using HOME.
    // Keep their place after service tools when we replace CARGO_HOME.
    if let Some(user) = env
        .get(OsStr::new("HOME"))
        .map(Path::new)
        .filter(|p| p.is_absolute())
        && let Some(path) = env.get(OsStr::new("PATH"))
    {
        let bin = user.join(".cargo/bin");
        let mut paths: Vec<_> = env::split_paths(path).collect();
        if !paths.contains(&bin) {
            paths.push(bin);
            cmd.env(
                "PATH",
                env::join_paths(paths).context("cannot set the author tool path")?,
            );
        }
    }
    cmd.arg("--writable")
        .arg(&home)
        .arg("--writable")
        .arg(&target)
        // Cap creates private scratch here and gives that to the run.
        .env("TMPDIR", tmp)
        .env("CARGO_HOME", home)
        .env("CARGO_TARGET_DIR", target)
        .env(
            "CARGO_BUILD_JOBS",
            limits.count(&CARGO_BUILD_JOBS).to_string(),
        )
        .env(
            "RUST_TEST_THREADS",
            limits.count(&RUST_TEST_THREADS).to_string(),
        );
    Ok(())
}

#[cfg(test)]
mod tests;
