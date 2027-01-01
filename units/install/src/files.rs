use anyhow::{Error, Result};
fn other(s: &str) -> Error {
    anyhow::anyhow!("{s}")
}
use rustix::fs::{Mode, OFlags, mkdirat, openat};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn directory(path: &Path, create: bool) -> Result<File> {
    if create {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(_) => return Err(other("cannot create the private stack directory")),
        }
    }
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| other("expected a private stack directory"))?;
    let m = dir
        .metadata()
        .map_err(|_| other("cannot inspect stack directory"))?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(other(
            "stack directories must be owned by the login user with mode 0700",
        ));
    }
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
    let invalid = || other("invalid private stack file (expected mode 0600)");
    let m = file.metadata().map_err(|_| invalid())?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.nlink() != 1
        || m.mode() & 0o777 != 0o600
        || m.len() > limit
    {
        return Err(invalid());
    }
    let bytes = read_bounded(file, limit).map_err(|_| invalid())?;
    bytes.filter(|b| !b.is_empty()).ok_or_else(invalid)
}

pub(super) fn child_dir(parent: &File, name: &str, create: bool) -> Result<File> {
    if create {
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(_) => return Err(other("cannot create stack CLI directory")),
        }
    }
    let dir = File::from(
        openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| other("expected a private stack CLI directory"))?,
    );
    let m = dir
        .metadata()
        .map_err(|_| other("cannot inspect stack CLI directory"))?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(other("expected stack CLI directory mode 0700"));
    }
    Ok(dir)
}

pub(super) fn read_at(parent: &File, name: &str, limit: u64) -> Result<Vec<u8>> {
    let file = open_at(parent, name.as_ref()).map_err(|_| other("missing stack CLI file"))?;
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

crate::integration_items!("src_files.rs");
