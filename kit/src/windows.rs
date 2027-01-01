//! Windows workers share job supervision and pinned local storage.
pub mod job;

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    os::windows::io::AsRawHandle,
    path::{Component, Path, PathBuf, Prefix},
};

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle,
};

fn invalid(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("unsafe Windows path: {}", path.display()),
    )
}

// Win32 recognizes a device even with an extension or a superscript digit.
fn device(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        other => matches!(
            other
                .strip_prefix("COM")
                .or_else(|| other.strip_prefix("LPT")),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        ),
    }
}

/// No device namespace, drive-relative names, streams or components Win32
/// might trim to a different name (including a parent directory).
pub fn validate(path: &Path) -> io::Result<()> {
    for part in path.components() {
        match part {
            Component::Prefix(p)
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                    && path.is_absolute() => {}
            Component::RootDir if path.is_absolute() => {}
            Component::CurDir => {}
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name.ends_with([' ', '.']) || name.contains([':', '/', '\\']) || device(&name) {
                    return Err(invalid(path));
                }
            }
            _ => return Err(invalid(path)),
        }
    }
    Ok(())
}

// Open the final component itself. Inspect the handle, never a second
// lookup by name. In particular, a junction can look like a directory.
fn checked(path: &Path, options: &mut OpenOptions, directory: bool) -> io::Result<File> {
    let file = options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    let expected = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !expected || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid(path));
    }
    Ok(file)
}

/// A local directory with every component open without delete sharing.
/// Keep the pins alive for as long as a path below it is in use.
pub struct Directory {
    path: PathBuf,
    pins: Vec<File>,
}

impl Directory {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reject reparse points at every level, creating missing directories
    /// one at a time if requested.
    pub fn open(path: &Path, create: bool) -> io::Result<Self> {
        validate(path)?;
        let absolute = std::path::absolute(path)?;
        validate(&absolute)?;
        let mut dir = Self {
            path: PathBuf::new(),
            pins: Vec::new(),
        };
        for part in absolute.components() {
            dir.path.push(part);
            if matches!(part, Component::Normal(_)) {
                dir.pin(create)?;
            }
        }
        Ok(dir)
    }

    fn pin(&mut self, create: bool) -> io::Result<()> {
        let open = || {
            checked(
                &self.path,
                // Cargo opens the parent for writing to create output directories.
                File::options().share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE),
                true,
            )
        };
        let file = match open() {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&self.path) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
                open()?
            }
            file => file?,
        };
        self.pins.push(file);
        Ok(())
    }

    fn child(&self, name: &str) -> io::Result<PathBuf> {
        let path = Path::new(name);
        validate(path)?;
        if path.file_name() != Some(path.as_os_str()) {
            return Err(invalid(path));
        }
        Ok(self.path.join(path))
    }

    /// Pin a regular file directly below this directory against writes
    /// and replacement. Refuse hard links as well as reparse points.
    pub fn read(&self, name: &str) -> io::Result<File> {
        let file = checked(
            &self.child(name)?,
            File::options().share_mode(FILE_SHARE_READ),
            false,
        )?;
        identity(&file)?;
        Ok(file)
    }

    /// Read a live log through its checked handle. Writers may append and
    /// rotate the name while a reader consumes the original file.
    pub fn snapshot(&self, name: &str) -> io::Result<File> {
        let file = checked(
            &self.child(name)?,
            File::options().share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE),
            false,
        )?;
        identity(&file)?;
        Ok(file)
    }

    /// Open one regular file for shared access and OS locking.
    pub fn lock_file(&self, name: &str, create: bool) -> io::Result<File> {
        // Preserve any cleanup marker on open. Contenders use the same
        // file, including over a crash. Only the OS lock denotes ownership.
        let file = checked(
            &self.child(name)?,
            File::options()
                .create(create)
                .truncate(false)
                .write(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE),
            false,
        )?;
        identity(&file)?;
        Ok(file)
    }

    pub fn lock(&self, name: &str, wait: bool) -> io::Result<Option<Lock>> {
        Lock::acquire(self.lock_file(name, true)?, wait)
    }

    /// Borrow the pins for the duration of this lock.
    pub fn claim(&self, name: &str, wait: bool) -> io::Result<Option<Claim<'_>>> {
        Ok(self
            .lock(name, wait)?
            .map(|lock| Claim { lock, _dir: self }))
    }
}

/// An exclusive file lock. Retain the parent pins until release.
#[must_use]
pub struct Lock(File);

impl Lock {
    pub fn acquire(file: File, wait: bool) -> io::Result<Option<Self>> {
        if wait {
            file.lock()?;
        } else {
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(Some(Lock(file)))
    }

    pub fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Implicit unlock on close may lag the handover.
        let _ = self.0.unlock();
    }
}

#[must_use]
pub struct Claim<'a> {
    lock: Lock,
    _dir: &'a Directory,
}

impl Claim<'_> {
    pub fn file(&self) -> &File {
        self.lock.file()
    }
}

/// A single-link file's volume serial number and file index.
pub fn identity(file: &File) -> io::Result<(u32, u64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: both the file and output buffer are live throughout the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks != 1 {
        return Err(io::Error::other("aliased file"));
    }
    Ok((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// A PID may be reused before its old pool record is reaped.
pub fn start_token(pid: u32) -> io::Result<u64> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, FILETIME},
        System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };

    // SAFETY: OpenProcess returns either null or an owned, non-inheritable handle.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        return Err(
            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                io::ErrorKind::NotFound.into()
            } else {
                error
            },
        );
    }
    // SAFETY: the non-null handle is ours, and all output buffers are writable.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let [mut start, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: process remains open throughout the query.
    if unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut start,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}
