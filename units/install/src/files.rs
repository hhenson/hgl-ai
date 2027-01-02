use crate::refusal::{Cause, Found, Told};
use anyhow::{Context, Result};
use rustix::fs::{Mode, OFlags, mkdirat, openat};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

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

/// What the private file `file` holds. `at` is its path, for a message alone.
pub(super) fn read_private(file: File, at: &Path, limit: u64) -> Result<Vec<u8>> {
    let m = file.metadata();
    let m = m.with_context(|| format!("cannot inspect {}", at.display()))?;
    let found = Found::new(&m).file().owner(unsafe { libc::geteuid() });
    let found = found.one_link().mode(0o600).at_most(limit);
    found.accept("unsafe private file", at)?;
    let bytes = read_bounded(file, limit);
    let bytes = bytes.with_context(|| format!("cannot read {}", at.display()))?;
    let wrong = |wrong: &str, cause| Told::of("unsafe private file", at, wrong, cause);
    let bytes =
        bytes.ok_or_else(|| wrong(&format!("it has more than {limit} bytes"), Cause::Large))?;
    anyhow::ensure!(!bytes.is_empty(), wrong("it is empty", Cause::Empty));
    Ok(bytes)
}

/// The private folder at the path `at`, as the entry of its last name in the open `parent`.
pub(super) fn child_dir(parent: &File, at: &Path, create: bool) -> Result<File> {
    let name = name_of(at)?;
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
    private(&dir, at)?;
    Ok(dir)
}

/// The private file at the path `at`, as the entry of its last name in the open `parent`.
pub(super) fn read_at(parent: &File, at: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = open_at(parent, name_of(at)?);
    let file = file.with_context(|| format!("cannot open {}", at.display()))?;
    read_private(file, at, limit)
}

fn name_of(at: &Path) -> Result<&OsStr> {
    at.file_name()
        .with_context(|| format!("no name in {}", at.display()))
}

// Closing the last local descriptor is insufficient if a simultaneous
// fork inherited it, or Managed pinned a duplicate. Unlock on every exit.
pub(crate) struct DirectoryLock(File);

impl DirectoryLock {
    pub fn acquire(file: File) -> Result<Self> {
        file.try_lock()?;
        Ok(Self(file))
    }

    /// As [`acquire`](Self::acquire), but let those that share it finish first: the sweep has
    /// the hub's directory for one call at a time, all day long.
    pub fn after_shared(file: File) -> Result<Self> {
        const LIMIT: Duration = Duration::from_secs(30);
        // Less than the sweep leaves between two calls.
        const EVERY: Duration = Duration::from_millis(10);
        Self::after(file, LIMIT, || std::thread::sleep(EVERY))
    }

    /// `pause` is called each time that others share it.
    fn after(file: File, limit: Duration, mut pause: impl FnMut()) -> Result<Self> {
        let end = Instant::now() + limit;
        loop {
            let busy = match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(e) => e,
            };
            // Who has it alone is another installer.
            if file.try_lock_shared().is_err() || Instant::now() >= end {
                let _ = file.unlock();
                return Err(busy.into());
            }
            file.unlock()?;
            pause();
        }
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
    use crate::refusal::tests::{chmod, file, place, why};

    #[test]
    fn a_folder_or_file_that_is_not_private_is_refused_by_its_path() {
        let (_dir, root, _) = place();
        let open = directory(&root, false).unwrap();
        let sub = root.join("sub");
        child_dir(&open, &sub, true).unwrap();
        chmod(&sub, 0o750);
        let said = format!(
            "unsafe private folder {}: its mode is 0750, not 0700",
            sub.display()
        );
        assert_eq!(why(directory(&sub, true)), said);
        assert_eq!(why(child_dir(&open, &sub, true)), said);

        let path = root.join("key");
        file(&path, "s3cret", 0o640);
        let read = |limit| why(read_at(&open, &path, limit));
        let at = format!("unsafe private file {}: ", path.display());
        assert_eq!(
            read(3),
            format!("{at}its mode is 0640, not 0600, and it has 6 bytes, more than 3")
        );
        file(&path, "", 0o600);
        assert_eq!(read(3), format!("{at}it is empty"));

        // The path is the caller's own, so a system that tells none of an open file is no loss.
        let given = Path::new("/given");
        file(&path, "s3cret", 0o640);
        for said in [
            why(read_at(&open, &given.join("key"), 9)),
            why(read_private(
                File::open(&path).unwrap(),
                &given.join("key"),
                9,
            )),
        ] {
            assert_eq!(
                said,
                "unsafe private file /given/key: its mode is 0640, not 0600"
            );
        }
        assert_eq!(
            why(child_dir(&open, &given.join("sub"), false)),
            "unsafe private folder /given/sub: its mode is 0750, not 0700"
        );

        // What the system said stays.
        let none = root.join("none/below");
        for (said, at, cause) in [
            (
                why(read_at(&open, &root.join("none"), 3)),
                root.join("none"),
                "os error 2",
            ),
            (
                why(child_dir(&open, &root.join("none"), false)),
                root.join("none"),
                "os error 2",
            ),
            (
                why(child_dir(&open, &path, false)),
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
