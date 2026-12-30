//! Forgotten sessions for one binding. The adaptor owns the writer lock, sandbox
//! policy, tag encoding, any reader guard in the binding and session installation.
//! Readers need no lock. Writers hold the same lock for import and forget.
//!
//! The staged tag and backup use the original Codex names. Publishing the tag
//! by rename commits the import. Until then the backup is authoritative, even
//! if the process exits after replacing the mark.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::binding::Binding;

fn syscall(value: libc::c_int) -> io::Result<libc::c_int> {
    if value < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

fn open_at(parent: RawFd, name: &CStr, flags: i32) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: name is terminated. Supply the promoted mode argument for O_CREAT.
    let fd = syscall(unsafe { libc::openat(parent, name.as_ptr(), flags, 0o600 as libc::c_uint) })?;
    // SAFETY: openat handed us a fresh descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn directory(parent: RawFd, name: &CStr, create: bool) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let flags = libc::O_DIRECTORY | libc::O_PATH;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::O_DIRECTORY | libc::O_RDONLY;
    match open_at(parent, name, flags) {
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
            // SAFETY: name is terminated and parent remains open.
            let made = syscall(unsafe { libc::mkdirat(parent, name.as_ptr(), 0o700) });
            if let Err(e) = made
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e);
            }
            open_at(parent, name, flags)
        }
        result => result,
    }
}

fn leaf(name: &str) -> io::Result<CString> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(CString::new(name)?)
}

/// A pinned sessions/.forgotten directory and the names for one binding.
pub struct Mark {
    dir: File,
    key: CString,
    backup: CString,
    staged: CString,
    replacement: CString,
}

impl Mark {
    /// Start at the checked login. Only forget needs to create missing parents.
    /// A missing directory otherwise returns NotFound. Preserve OS errors for
    /// callers that distinguish sandbox denial from ordinary access errors.
    pub fn open(login: &Path, binding: &Binding, create: bool) -> io::Result<Self> {
        let key = binding.key();
        let name = leaf(&key)?;
        let login = CString::new(login.as_os_str().as_encoded_bytes())?;
        let login = directory(libc::AT_FDCWD, &login, false)?;
        let sessions = directory(login.as_raw_fd(), c"sessions", create)?;
        let dir = directory(sessions.as_raw_fd(), c".forgotten", create)?;
        Ok(Self {
            dir,
            key: name,
            backup: leaf(&format!(".import-{key}"))?,
            staged: leaf(&format!(".import-tag-{key}"))?,
            replacement: leaf(&format!(".import-new-{key}"))?,
        })
    }

    fn regular(&self, name: &CStr, flags: i32) -> io::Result<File> {
        let file = open_at(
            self.dir.as_raw_fd(),
            name,
            flags | libc::O_NONBLOCK | libc::O_NOCTTY,
        )?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("invalid forgotten mark"));
        }
        Ok(file)
    }

    fn get(&self, name: &CStr) -> io::Result<Option<File>> {
        optional(self.regular(name, libc::O_RDONLY))
    }

    /// The effective mark, including during an interrupted import.
    pub fn read(&self) -> io::Result<Option<String>> {
        loop {
            let current = self.get(&self.key)?;
            if let Some(old) = self.get(&self.backup)?
                && self.get(&self.staged)?.is_some()
            {
                return io::read_to_string(old).map(Some);
            }
            // Rollback may have replaced the filtered file between opens.
            match current {
                Some(file) if file.metadata()?.nlink() == 0 => continue,
                Some(file) => return io::read_to_string(file).map(Some),
                None => return Ok(None),
            }
        }
    }

    /// Open for forget under the writer lock. Recover before appending so
    /// that a later rollback cannot discard the new lines.
    pub fn append(&mut self) -> io::Result<File> {
        self.recover()?;
        self.regular(&self.key, libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND)
    }

    fn remove(&self, name: &CStr) -> io::Result<()> {
        // SAFETY: name is terminated and dir remains open.
        let result = unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) };
        optional(syscall(result)).map(drop)
    }

    fn rename(&self, name: &CStr, dest: &File, to: &CStr) -> io::Result<()> {
        // SAFETY: both names are terminated and both directories remain open.
        syscall(unsafe {
            libc::renameat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                dest.as_raw_fd(),
                to.as_ptr(),
            )
        })
        .map(drop)
    }

    /// Under the writer lock, undo an unfinished import or clean up a committed
    /// one. The binding's own files never decide which. Safe to repeat.
    pub fn recover(&mut self) -> io::Result<()> {
        let staged = self.get(&self.staged)?.is_some();
        let backup = self.get(&self.backup)?.is_some();
        let replacement = self.get(&self.replacement)?.is_some();
        if backup {
            if staged {
                self.get(&self.key)?;
                self.rename(&self.backup, &self.dir, &self.key)?;
            }
            // Before replacement both names refer to one inode and rename does nothing.
            self.remove(&self.backup)?;
        }
        if staged {
            self.remove(&self.staged)?;
        }
        if replacement {
            self.remove(&self.replacement)?;
        }
        Ok(())
    }

    fn write_new(&self, name: &CStr, data: &[u8]) -> io::Result<()> {
        self.regular(name, libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY)?
            .write_all(data)
    }

    /// Under the writer lock recover first, then clear all matching lines.
    /// Only for a change, encode the tag given the original mark, then set
    /// any adaptor reader guard after staging and before replacing the mark.
    /// With None the adaptor can install normally. Otherwise finish installation
    /// with Pending::publish or call Pending::rollback on failure.
    pub fn begin(
        &mut self,
        name: &str,
        id: &str,
        encode: impl FnOnce(&str) -> io::Result<Vec<u8>>,
        guard: impl FnOnce(&str) -> io::Result<()>,
    ) -> io::Result<Option<Pending<'_>>> {
        self.recover()?;
        let Some(file) = self.get(&self.key)? else {
            return Ok(None);
        };
        let text = io::read_to_string(file)?;
        let matches = |line: &str| line == name || line == id;
        if !text.lines().any(matches) {
            return Ok(None);
        }
        let tag = encode(&text)?;
        let mut kept = String::new();
        for line in text.lines().filter(|line| !matches(line)) {
            kept.push_str(line);
            kept.push('\n');
        }
        let setup = || -> io::Result<()> {
            self.write_new(&self.replacement, kept.as_bytes())?;
            self.write_new(&self.staged, &tag)?;
            guard(&text)?;
            let dir = self.dir.as_raw_fd();
            // SAFETY: both names are terminated and dir remains open.
            syscall(unsafe { libc::linkat(dir, self.key.as_ptr(), dir, self.backup.as_ptr(), 0) })?;
            self.rename(&self.replacement, &self.dir, &self.key)
        };
        if let Err(error) = setup() {
            self.recover()?;
            return Err(error);
        }
        Ok(Some(Pending(self)))
    }
}

/// Dropping this leaves an interrupted import for the next writer to recover.
#[must_use]
pub struct Pending<'a>(&'a mut Mark);

impl Pending<'_> {
    pub fn rollback(self) -> io::Result<()> {
        self.0.recover()
    }

    /// Final installation step. On failure restore the old mark. Once the tag
    /// moves, cleanup may wait for the next writer without undoing publication.
    pub fn publish(self, directory: &File, tag: &str) -> io::Result<()> {
        let mark = self.0;
        let publish = || {
            let to = leaf(tag)?;
            mark.regular(&mark.staged, libc::O_RDONLY)?;
            mark.rename(&mark.staged, directory, &to)
        };
        if let Err(e) = publish() {
            mark.recover()?;
            return Err(e);
        }
        let _ = mark.remove(&mark.backup);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
