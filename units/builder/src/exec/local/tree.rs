//! A tree checkout can share its refs and object store with other places.
//! Only the fetch of main gets write access to that store. A step or a query reads it.
use super::Local;
use crate::{
    exec::{Cancel, ResourceWait},
    lock::FileLock,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

fn open_file(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn pointer(path: &Path) -> Result<String> {
    let file = open_file(path)?;
    ensure!(file.metadata()?.is_file(), "invalid Git pointer");
    let mut text = String::new();
    file.take(8193).read_to_string(&mut text)?;
    ensure!(text.len() <= 8192, "oversized Git pointer");
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

struct LinkedTree {
    common: PathBuf,
    gitdir: PathBuf,
}

// Match tree's worktrees/<name> registration in both directions. In
// particular, never grant an arbitrary directory named by a .git file.
fn linked_tree(src: &Path, repo: Option<&str>) -> Result<Option<LinkedTree>> {
    ensure!(
        src.canonicalize()? == src && repo.is_none_or(hgl_ai_kit::hub::is_repo),
        "invalid tree checkout"
    );
    let link = src.join(".git");
    if link.symlink_metadata()?.is_dir() {
        // A standalone repository already lies inside the working directory.
        return Ok(None);
    }
    let text = pointer(&link)?;
    let gitdir = src.join(
        text.strip_prefix("gitdir: ")
            .context("invalid worktree pointer")?,
    );
    let gitdir = gitdir.canonicalize()?;
    let common = gitdir
        .parent()
        .and_then(Path::parent)
        .context("missing shared clone")?;
    let root = common
        .parent()
        .and_then(Path::parent)
        .context("missing tree root")?;
    let name = common.file_name().and_then(|name| name.to_str());
    let repo = repo
        .or(name.filter(|name| hgl_ai_kit::hub::is_repo(name)))
        .context("missing shared clone")?;
    ensure!(
        src.starts_with(root)
            && !src.starts_with(root.join("clones"))
            && common == root.join("clones").join(repo)
            && gitdir.parent() == Some(common.join("worktrees").as_path())
            && gitdir
                .join(pointer(&gitdir.join("commondir"))?)
                .canonicalize()?
                == common
            && Path::new(&pointer(&gitdir.join("gitdir"))?) == link,
        "worktree does not belong to the tree clone for {repo}"
    );
    Ok(Some(LinkedTree {
        common: common.to_owned(),
        gitdir,
    }))
}

/// Tree's work root, for a checkout that tree made as a worktree of its shared clone.
pub(super) fn work_root(src: &Path) -> Option<PathBuf> {
    let tree = linked_tree(&src.canonicalize().ok()?, None).ok()??;
    Some(tree.common.parent()?.parent()?.to_owned())
}

/// What a command that reads the checkout `src` needs: it, and the shared clone with its
/// Git directory and objects. A checkout with any other Git pointer gets only itself.
pub(super) fn checkout_reads(src: &Path) -> io::Result<Vec<PathBuf>> {
    let src = src.canonicalize()?;
    let clone = linked_tree(&src, None).ok().flatten();
    Ok(std::iter::once(src)
        .chain(clone.map(|tree| tree.common))
        .collect())
}

// When tree has a clone lock, coordinate with its own Git commands too.
// Tree reserves turn-<64 hex digits>.lock for turn locks.
fn tree_lock(common: &Path, repo: &str, cancel: &Cancel) -> Result<Option<FileLock>> {
    let locks = common
        .parent()
        .context("missing clones directory")?
        .join(".locks");
    if !locks.try_exists()? {
        return Ok(None);
    }
    ensure!(
        locks.symlink_metadata()?.is_dir(),
        "invalid tree lock directory"
    );
    let reserved = repo
        .to_ascii_lowercase()
        .strip_prefix("turn-")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()));
    let name = if reserved {
        format!(".{repo}.lock")
    } else {
        format!("{repo}.lock")
    };
    let lock = match File::options()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(locks.join(name))
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(lock.metadata()?.is_file(), "invalid tree clone lock");
    let mut lock = Some(lock);
    ResourceWait::unbounded("the fetch of main", cancel)
        .until(|| FileLock::try_file(&mut lock))
        .map_err(anyhow::Error::msg)
        .map(Some)
}

impl Local {
    pub(super) fn proof_tree(
        &self,
        src: &Path,
        repo: &str,
        args: &[&str],
        lines: Option<crate::exec::Lines<'_>>,
    ) -> Result<std::process::Output> {
        let mut cmd = self.git_command(src, args);
        // Concurrent gate proofs need private indexes even for standalone trees.
        let linked = linked_tree(src, Some(repo))?.unwrap_or_else(|| LinkedTree {
            common: src.join(".git"),
            gitdir: src.join(".git"),
        });
        // merge-tree starts an object transaction even for a fast-forward.
        // write-tree may recreate loose trees when the cache-tree is stale.
        let tmp = tempfile::tempdir()?;
        let scratch = tmp.path().canonicalize()?;
        let objects = scratch.join("objects");
        fs::create_dir_all(objects.join("info"))?;
        // The file uses one absolute path per line, so colons in the clone
        // path are literal (unlike GIT_ALTERNATE_OBJECT_DIRECTORIES).
        let alternate = linked.common.join("objects");
        let path = alternate.to_str().context("invalid Git object path")?;
        ensure!(!path.contains(['\n', '\r']), "invalid Git object path");
        fs::write(objects.join("info/alternates"), format!("{path}\n"))?;
        cmd.env("GIT_OBJECT_DIRECTORY", objects);
        if args == super::super::INDEX_TREE {
            // write-tree takes a mandatory lock even for a clean index.
            let index = scratch.join("index");
            match open_file(&linked.gitdir.join("index")) {
                Ok(mut file) => {
                    ensure!(file.metadata()?.is_file(), "invalid Git index");
                    io::copy(&mut file, &mut File::create_new(&index)?)?;
                }
                // A missing index represents an empty tree. A zero-byte file does not.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            cmd.env("GIT_INDEX_FILE", index);
        }
        let mut launch = self
            .launcher
            .start("git", &[&scratch], &[src, &linked.common])?;
        if let Some(lines) = lines {
            launch = launch.with_input(lines);
        }
        Ok(launch.capture(&cmd)?)
    }

    pub(super) fn fetch_tree_main(&self, src: &Path, repo: &str, cancel: &Cancel) -> Result<()> {
        let clone = linked_tree(src, Some(repo))?.map(|tree| tree.common);
        let _held = clone
            .as_deref()
            .map(|path| tree_lock(path, repo, cancel))
            .transpose()?;
        // Run in the shared clone, which has the remote and the ref. Then the fetch
        // needs no grant of the checkout, whose .git a macOS fetch cannot read. A
        // standalone repository lies inside its checkout. Record the grant before
        // launch, separately from recipe step permissions. The account's conditional
        // settings still hold for the checkout and its branch.
        let dir = clone.as_deref().unwrap_or(src);
        let cmd = self.git_command(dir, super::super::FETCH_MAIN);
        let result = self
            .launcher
            .start("fetch", &[dir], &[])?
            .git_config_from(src)
            .capture_within(&cmd, self.waits.get().fetch_main, cancel)?;
        ensure!(result.status.success(), "cannot fetch origin/main");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#3339: a child that another thread has forked holds such a copy until its
    /// `exec`.
    #[test]
    fn the_clone_lock_ends_with_its_guard_and_not_with_the_last_copy_of_its_file() {
        let root = tempfile::tempdir().unwrap();
        let common = root.path().join("clones/demo");
        let locks = root.path().join("clones/.locks");
        fs::create_dir_all(&locks).unwrap();
        fs::write(locks.join("demo.lock"), "").unwrap();
        let take = || tree_lock(&common, "demo", &Cancel::default());
        let held = take().unwrap().unwrap();
        let _copy = held.copy();
        let path = locks.join("demo.lock");
        assert!(FileLock::try_lock_existing(&path).unwrap().is_none());
        drop(held);
        assert!(FileLock::try_lock_existing(&path).unwrap().is_some());
        assert!(take().unwrap().is_some());
    }
}
