use crate::refusal::Found;
use anyhow::{Context, Result};
use rustix::fs::{Mode, OFlags, mkdirat, openat};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Where an open file or folder is, for a message alone.
pub(super) fn place(file: &File) -> PathBuf {
    #[cfg(target_os = "macos")]
    let path = rustix::fs::getpath(file).ok().map(|path| {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(path.into_bytes()).into()
    });
    #[cfg(not(target_os = "macos"))]
    let path = {
        use std::os::fd::AsRawFd;
        fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
    };
    path.unwrap_or_else(|| "(a path that the system does not tell)".into())
}

fn private(dir: &File, path: &Path) -> Result<()> {
    let m = dir.metadata();
    let m = m.with_context(|| format!("cannot inspect the folder {}", path.display()))?;
    let found = Found::new(&m).owner(unsafe { libc::geteuid() }).mode(0o700);
    found.accept("unsafe private folder", path)
}

pub(super) fn directory(path: &Path, create: bool) -> Result<File> {
    if create {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(e) => {
                let why = format!("cannot create the private folder {}", path.display());
                return Err(e).context(why);
            }
        }
    }
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("cannot open the private folder {}", path.display()))?;
    private(&dir, path)?;
    Ok(dir)
}

/// Open the entry `name` of `parent` to read it: never through a link, and without a wait
/// where it is a pipe. The caller checks what it is and whose.
pub(super) fn open_at(parent: &File, name: &OsStr) -> rustix::io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    openat(parent, name, flags, Mode::empty()).map(File::from)
}

/// All of `file`, or `None` if it has more than `limit` bytes.
pub(super) fn read_bounded(file: File, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

pub(super) fn read_private(file: File, limit: u64) -> Result<Vec<u8>> {
    let at = place(&file);
    let m = file.metadata();
    let m = m.with_context(|| format!("cannot inspect {}", at.display()))?;
    let found = Found::new(&m).file().owner(unsafe { libc::geteuid() });
    let found = found.one_link().mode(0o600).at_most(limit);
    found.accept("unsafe private file", &at)?;
    let bytes = read_bounded(file, limit);
    let bytes = bytes.with_context(|| format!("cannot read {}", at.display()))?;
    let bytes = bytes.with_context(|| {
        let at = at.display();
        format!("unsafe private file {at}: it has more than {limit} bytes")
    })?;
    anyhow::ensure!(
        !bytes.is_empty(),
        "unsafe private file {}: it is empty",
        at.display()
    );
    Ok(bytes)
}

pub(super) fn child_dir(parent: &File, name: &str, create: bool) -> Result<File> {
    let at = place(parent).join(name);
    if create {
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(e) => {
                let why = format!("cannot create the private folder {}", at.display());
                return Err(e).context(why);
            }
        }
    }
    let dir = File::from(
        openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .with_context(|| format!("cannot open the private folder {}", at.display()))?,
    );
    private(&dir, &at)?;
    Ok(dir)
}

pub(super) fn read_at(parent: &File, name: &str, limit: u64) -> Result<Vec<u8>> {
    let file = open_at(parent, name.as_ref());
    let file =
        file.with_context(|| format!("cannot open {}", place(parent).join(name).display()))?;
    read_private(file, limit)
}

// Closing the last local descriptor is insufficient if a simultaneous
// fork inherited it, or Managed pinned a duplicate. Unlock on every exit.
pub(crate) struct DirectoryLock(File);

impl DirectoryLock {
    pub fn acquire(file: File) -> Result<Self> {
        file.try_lock()?;
        Ok(Self(file))
    }

    /// Beside others that only read. [`DirectoryLock::acquire`] is refused meanwhile.
    pub fn shared(file: File) -> Result<Self> {
        file.try_lock_shared()?;
        Ok(Self(file))
    }
}
impl std::ops::Deref for DirectoryLock {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}
impl Drop for DirectoryLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refusal::tests::{chmod, file, place as scratch, why};

    #[test]
    fn a_folder_or_file_that_is_not_private_is_refused_by_its_path() {
        let (_dir, root, _) = scratch();
        assert_eq!(place(&File::open(&root).unwrap()), root);
        let open = directory(&root, false).unwrap();
        let sub = root.join("sub");
        child_dir(&open, "sub", true).unwrap();
        chmod(&sub, 0o750);
        let said = format!(
            "unsafe private folder {}: its mode is 0750, not 0700",
            sub.display()
        );
        assert_eq!(why(directory(&sub, true)), said);
        assert_eq!(why(child_dir(&open, "sub", true)), said);

        let path = root.join("key");
        file(&path, "s3cret", 0o640);
        let read = |limit| why(read_at(&open, "key", limit));
        let at = format!("unsafe private file {}: ", path.display());
        assert_eq!(
            read(3),
            format!("{at}its mode is 0640, not 0600, and it has 6 bytes, more than 3")
        );
        file(&path, "", 0o600);
        assert_eq!(read(3), format!("{at}it is empty"));

        // What the system said stays.
        let none = root.join("none/below");
        for (said, at, cause) in [
            (
                why(read_at(&open, "none", 3)),
                root.join("none"),
                "os error 2",
            ),
            (
                why(child_dir(&open, "none", false)),
                root.join("none"),
                "os error 2",
            ),
            (
                why(child_dir(&open, "key", false)),
                path.clone(),
                "os error 20",
            ),
            (why(directory(&path, false)), path.clone(), "os error 20"),
            (why(directory(&none, true)), none.clone(), "os error 2"),
        ] {
            assert!(
                said.starts_with("cannot ") && said.contains(&*at.to_string_lossy()),
                "{said}"
            );
            assert!(said.contains(cause), "{said}");
        }
    }
}

crate::integration_items!("src_files.rs");
