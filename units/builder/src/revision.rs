//! Fetch one commit into an empty tree. The Windows owner runs this in
//! its own job, before it reads a recipe. Also exercised with local Git.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    path::Path,
    process::{Command, Stdio},
};

pub fn check_head(head: &str) -> Result<()> {
    ensure!(
        crate::check_head(head).is_ok() && !head.bytes().any(|b| b.is_ascii_uppercase()),
        "expected a full lowercase commit ID"
    );
    Ok(())
}

pub(crate) fn clear_git_env(cmd: &mut Command) {
    // In particular an inherited GIT_DIR, index, or object store must
    // never redirect these commands to the invoking user's checkout.
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            cmd.env_remove(key);
        }
    }
}

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    clear_git_env(&mut cmd);
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-replace-objects",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=.git/no-hooks",
        ]);
    cmd
}

fn verify(tree: &Path, revision: &str, wanted: &str) -> Result<()> {
    let output = git(tree)
        .args(["rev-parse", "--verify", revision])
        .output()?;
    ensure!(
        output.status.success() && output.stdout.trim_ascii() == wanted.as_bytes(),
        "revision does not match requested commit"
    );
    Ok(())
}

pub fn checkout(tree: &Path, source: &OsStr, head: &OsStr) -> Result<()> {
    let head = head.to_str().context("invalid revision")?;
    check_head(head)?;
    ensure!(
        tree.read_dir()?.next().is_none(),
        "checkout needs an empty tree"
    );
    ensure!(
        git(tree)
            .args(["init", "--quiet", "--template="])
            .status()?
            .success(),
        "git init failed"
    );
    ensure!(
        git(tree)
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-recurse-submodules",
                "--depth=1",
                "--"
            ])
            .arg(source)
            .arg(head)
            .status()?
            .success(),
        "revision unavailable"
    );
    verify(tree, "FETCH_HEAD^{commit}", head)?;
    ensure!(
        git(tree)
            .args([
                "checkout",
                "--quiet",
                "--detach",
                "--no-recurse-submodules",
                head
            ])
            .status()?
            .success(),
        "checkout failed"
    );
    verify(tree, "HEAD^{commit}", head)?;
    let clean = git(tree)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()?;
    ensure!(
        clean.status.success() && clean.stdout.is_empty(),
        "checkout is not clean"
    );
    Ok(())
}
