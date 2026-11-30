use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use hgl_ai_build::lock::FileLock;

/// Seed a task's Cargo home once. Cargo handles locking its own cache after publication.
pub(super) fn prepare(task: &Path, src: &Path) -> io::Result<PathBuf> {
    let source = std::env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(|home| src.join(home))
        .or_else(|| hgl_ai_config::expand("~/.cargo").ok());
    seed(task, source.as_deref())
}

fn seed(task: &Path, source: Option<&Path>) -> io::Result<PathBuf> {
    let home = std::path::absolute(task.join("cargo-home"))?;
    let _lock = FileLock::lock(&task.join("cargo-home.lock"))?;
    if home.is_dir() {
        return Ok(home);
    }

    // Discard an interrupted seed. The final directory is only published after copying.
    let staging = task.join("cargo-home.seed");
    match fs::remove_dir_all(&staging) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::create_dir(&staging)?;
    if let Some(source) = source {
        // Cargo can unpack registry sources from the archives and restore Git checkouts
        // from the bare repositories. Leave Cargo's locks and usage database behind.
        for part in ["registry/index", "registry/cache", "git/db"] {
            copy_cache(&source.join(part), &staging.join(part))?;
        }
    }
    fs::rename(staging, &home)?;
    Ok(home)
}

fn copy_cache(source: &Path, dest: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    fs::create_dir_all(dest)?;
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = dest.join(entry.file_name());
        if kind.is_dir() {
            copy_cache(&entry.path(), &target)?;
        } else if kind.is_file() {
            // New files have local write permissions and share no inodes with the seed.
            match File::open(entry.path()) {
                Ok(mut from) => {
                    io::copy(&mut from, &mut File::create(target)?)?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}
