//! Cargo state for local checks (#6517). Tree retains its own tmp directory
//! across turns and removes it with the task. Only build is copied to a gate.
use crate::{
    Env,
    job::Job,
    limits::{CARGO_BUILD_JOBS, Count, Limits, RUST_TEST_THREADS},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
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
pub(crate) fn verified_dir(path: &Path, device: u64, label: &str) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("cannot inspect {label} directory {name}"))?;
    ensure!(
        meta.is_dir(),
        "{label} requires a real directory at {name} (no links)"
    );
    ensure!(
        meta.dev() == device,
        "{label} directory {name} is on a different filesystem from the task"
    );
    Ok(())
}

pub(crate) fn private_child(
    parent: &Path,
    name: &str,
    device: u64,
    label: &str,
) -> Result<PathBuf> {
    let path = parent.join(name);
    match DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => anyhow::bail!("cannot create {label} directory {name}: {e}"),
    }
    verified_dir(&path, device, label)?;
    Ok(path)
}

fn directory(path: &Path, device: u64) -> Result<()> {
    verified_dir(path, device, "author Cargo")
}

fn child(parent: &Path, name: &str, device: u64) -> Result<PathBuf> {
    private_child(parent, name, device, "author Cargo")
}

const ROOT: &str = "tmp/author-cargo";

/// The author's CARGO_HOME, which [`grant`] makes.
pub(crate) fn cargo_home(task: &Path) -> PathBuf {
    task.join(ROOT).join("home")
}
pub(super) fn grant(
    cmd: &mut Command,
    env: &Env,
    j: &Job,
    limits: &Limits,
    task: &Path,
    checkout: &Path,
) -> Result<()> {
    // Checkout::open resolved both paths. The task state holds the journal
    // and caches even when it is a sibling of a direct checkout.
    let temporary = env
        .get(OsStr::new("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .canonicalize()
        .context("cannot check the host temporary directory for author Cargo")?;
    let root = task.join(ROOT);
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

    let figures = j.figures.get().unwrap_or(&Value::Null);
    let count = |count: &Count| {
        let count = limits.count_on(count, figures, &j.binding.host);
        count.to_string()
    };
    cmd.arg("--writable")
        .arg(&home)
        .arg("--writable")
        .arg(&target)
        // Cap creates private scratch here and gives that to the run.
        .env("TMPDIR", tmp)
        .env("CARGO_HOME", home)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_JOBS", count(&CARGO_BUILD_JOBS))
        .env("RUST_TEST_THREADS", count(&RUST_TEST_THREADS));
    Ok(())
}

#[cfg(test)]
mod tests;
