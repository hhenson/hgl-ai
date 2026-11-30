use std::fs::{self, File};
use std::io::{self, Write};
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
        if let Some(source) = source {
            copy_config(source, &home)?;
        }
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
        copy_config(source, &staging)?;
        // Cargo can unpack registry sources from the archives and restore Git checkouts
        // from the bare repositories. Leave Cargo's locks and usage database behind.
        for part in ["registry/index", "registry/cache", "git/db"] {
            copy_cache(&source.join(part), &staging.join(part))?;
        }
    }
    fs::rename(staging, &home)?;
    Ok(home)
}

fn copy_config(source: &Path, dest: &Path) -> io::Result<()> {
    // Cargo reads both spellings. Seed configuration only, leaving registry credentials behind.
    for name in ["config", "config.toml"] {
        let target = dest.join(name);
        if target.exists() {
            continue;
        }
        let data = match fs::read(source.join(name)) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let data = rebase_source_paths(&data, source.parent()).unwrap_or(data);
        let mut staged = tempfile::NamedTempFile::new_in(dest)?;
        staged.write_all(&data)?;
        // Existing task homes may predate configuration seeding. Publish each missing
        // file atomically, and preserve any task-local configuration already present.
        match staged.persist_noclobber(target) {
            Ok(_) => {}
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.error),
        }
    }
    Ok(())
}

/// Cargo resolves directory sources relative to the parent of the config directory.
fn rebase_source_paths(data: &[u8], base: Option<&Path>) -> Option<Vec<u8>> {
    let base = base?;
    let mut config: toml::Table = std::str::from_utf8(data).ok()?.parse().ok()?;
    let sources = config.get_mut("source")?.as_table_mut()?;
    let mut changed = false;
    for source in sources
        .iter_mut()
        .filter_map(|(_, value)| value.as_table_mut())
    {
        for setting in ["directory", "local-registry"] {
            if let Some(toml::Value::String(path)) = source.get_mut(setting)
                && Path::new(path.as_str()).is_relative()
                && let Some(absolute) = base.join(path.as_str()).to_str()
            {
                *path = absolute.to_owned();
                changed = true;
            }
        }
    }
    if changed {
        return toml::to_string(&config).ok().map(String::into_bytes);
    }
    None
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
