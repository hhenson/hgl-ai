//! The tester's own program, kept for the steps that start by it (hgl-ai#6190).
//!
//! A packed step starts by this program inside cap. A roll puts another version at the
//! path that it came from, while the old tester still has steps to start. So each tester
//! starts its steps from a copy of what it is itself.
use std::{
    fs::{File, TryLockError},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    process::{Command, Stdio},
};
use tempfile::TempPath;

/// What a copy is called, with six letters or digits between.
const NAME: (&str, &str) = ("tester-", ".kept");

/// A copy, held with `flock` for as long as this is there: also a tester that is killed
/// lets it go.
#[derive(Debug)]
pub struct Own {
    path: TempPath,
    _held: File,
}

/// The program that this process runs. On a Mac only its path tells it, so a service opens it
/// before it waits for anything: a roll can put another version there meanwhile.
pub fn running() -> io::Result<File> {
    if cfg!(all(target_os = "linux", not(test))) {
        File::open("/proc/self/exe")
    } else {
        File::open(super::launch::packed::executable()?)
    }
}

impl Own {
    /// Keep a copy of `program` in `dir`, one that runs. To be called before anything else
    /// starts here: a child that is forked meanwhile has the copy open to write, and then it
    /// cannot run yet.
    pub fn keep(dir: &Path, program: File) -> io::Result<Self> {
        loop {
            let own = Self::copy(dir, &program)?;
            match proved(own.path()) {
                Ok(()) => return Ok(own),
                // Such a child has it open, until it runs a program of its own.
                Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {}
                Err(e) => {
                    let why = format!(
                        "a copy in {} does not run, `root` has to be where programs can: {e}",
                        dir.display()
                    );
                    return Err(io::Error::new(e.kind(), why));
                }
            }
        }
    }

    fn copy(dir: &Path, mut program: &File) -> io::Result<Self> {
        match std::fs::create_dir(dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        // What a link leads to is not the tester's to clean.
        if !dir.symlink_metadata()?.is_dir() {
            let why = format!("{} is not a directory", dir.display());
            return Err(io::Error::new(io::ErrorKind::NotADirectory, why));
        }
        let dir = dir.canonicalize()?;
        drop_stale(&dir)?;
        loop {
            let mut copy = tempfile::Builder::new()
                .prefix(NAME.0)
                .suffix(NAME.1)
                .tempfile_in(&dir)?;
            io::Seek::rewind(&mut program)?;
            io::copy(&mut program, copy.as_file_mut())?;
            copy.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o500))?;
            // Nothing may have it open to write once it runs.
            let path = copy.into_temp_path();
            // Another tester that starts now can take it for a stale one, until it is held.
            if let Some(held) = open(&path)?
                && lock(&held)?
                && is_at(&held, &path)?
            {
                return Ok(Self { path, _held: held });
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Start it as a step does. It says that it is there, and ends without a permit.
fn proved(program: &Path) -> io::Result<()> {
    let out = Command::new(program)
        .arg(super::launch::packed::ARG)
        .stdin(Stdio::null())
        .output()?;
    if out.stdout == super::launch::packed::THERE {
        return Ok(());
    }
    Err(io::Error::other(format!("it ended with {}", out.status)))
}

/// The regular file at `path`. None if there is none, or something else.
fn open(path: &Path) -> io::Result<Option<File>> {
    // A socket cannot be opened at all.
    match path.symlink_metadata() {
        Ok(there) if there.is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    match file {
        Ok(file) => Ok(file.metadata()?.is_file().then_some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        // A link, for `O_NOFOLLOW`.
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Take the lock of `file`. False if another tester has it: any other error is one.
fn lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => {
            Err(io::Error::new(e.kind(), format!("cannot lock a copy: {e}")))
        }
    }
}

/// Whether `path` still names `file`.
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    let there = match path.symlink_metadata() {
        Ok(there) => there,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let file = file.metadata()?;
    Ok((file.dev(), file.ino()) == (there.dev(), there.ino()))
}

/// Whether a file of this name is a copy that a tester made.
fn is_copy(name: &std::ffi::OsStr) -> bool {
    let name = name.to_str().and_then(|n| n.strip_prefix(NAME.0));
    name.and_then(|n| n.strip_suffix(NAME.1))
        .is_some_and(|n| n.len() == 6 && n.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Remove the copies that no tester holds, and nothing else.
fn drop_stale(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !is_copy(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        if let Some(file) = open(&path)?
            && lock(&file)?
            && is_at(&file, &path)?
        {
            remove(&path)?;
        }
    }
    Ok(())
}

/// Remove a stale copy. A tester that starts now takes its own one back if it finds it locked,
/// so it can be gone.
fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    crate::integration_items!("src_exec_own.rs");

    /// A place with a program that holds `text`.
    fn site(text: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let place = tempfile::tempdir().unwrap();
        let (dir, program) = (place.path().join("program"), place.path().join("tester"));
        fs::write(&program, text).unwrap();
        (place, dir, program)
    }

    #[test]
    fn a_copy_stays_as_it_was_and_goes_once_no_tester_holds_it() {
        let (place, dir, program) = site("old");
        let copies = || fs::read_dir(&dir).unwrap().count();
        let old = Own::copy(&dir, &File::open(&program).unwrap()).unwrap();

        // As a roll does it, and then a way back that ends without a file. What was opened
        // before stays what it was.
        let opened = File::open(&program).unwrap();
        fs::write(place.path().join("new"), "new").unwrap();
        fs::rename(place.path().join("new"), &program).unwrap();
        let late = Own::copy(&dir, &opened).unwrap();
        assert_eq!(fs::read(late.path()).unwrap(), b"old");
        drop(late);
        let new = Own::copy(&dir, &File::open(&program).unwrap()).unwrap();
        fs::remove_file(&program).unwrap();
        assert_eq!(fs::read(old.path()).unwrap(), b"old");
        assert_eq!(fs::read(new.path()).unwrap(), b"new");
        assert_eq!(copies(), 2);

        // One that ends takes its copy with it, and one that is killed leaves it.
        drop(old);
        assert_eq!(copies(), 1);
        let left = dir.join("tester-Left01.kept");
        fs::write(&left, "killed").unwrap();
        fs::write(&program, "next").unwrap();
        let next = Own::copy(&dir, &File::open(&program).unwrap()).unwrap();
        assert!(!left.exists());
        assert_eq!(fs::read(new.path()).unwrap(), b"new");
        assert_eq!(fs::read(next.path()).unwrap(), b"next");
        assert_eq!(copies(), 2);
    }

    #[test]
    fn a_start_removes_nothing_but_copies() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let (place, dir, program) = site("tester");
        // A path need not be UTF-8. A Mac's file system takes no such name.
        #[cfg(target_os = "linux")]
        let dir = dir.with_file_name(std::ffi::OsStr::from_bytes(b"program-\xff"));
        let program = File::open(program).unwrap();
        fs::create_dir(&dir).unwrap();
        let other = place.path().join("other");
        fs::create_dir(&other).unwrap();
        let far = other.join("tester-Other1.kept");
        for file in [&far, &dir.join("notes"), &dir.join("tester-notes.kept")] {
            fs::write(file, "").unwrap();
        }
        fs::create_dir(dir.join("tester-Direct.kept")).unwrap();
        symlink(&far, dir.join("tester-Linked.kept")).unwrap();
        let named =
            |name: &str| std::ffi::CString::new(dir.join(name).as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path that ends in NUL.
        assert_eq!(
            unsafe { libc::mkfifo(named("tester-Pipe01.kept").as_ptr(), 0o600) },
            0
        );
        // On a Mac only root makes a socket this way.
        #[cfg(target_os = "linux")]
        assert_eq!(
            // SAFETY: the same.
            unsafe {
                libc::mknod(
                    named("tester-Socket.kept").as_ptr(),
                    libc::S_IFSOCK | 0o600,
                    0,
                )
            },
            0
        );
        let there = fs::read_dir(&dir).unwrap().count();
        drop(Own::copy(&dir, &program).unwrap());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), there);

        // Nor does it follow a link in place of its directory.
        let link = place.path().join("link");
        symlink(&other, &link).unwrap();
        let e = Own::copy(&link, &program).unwrap_err();
        assert!(e.to_string().ends_with("link is not a directory"), "{e}");
        assert!(far.exists());
    }

    #[test]
    fn only_a_lock_that_another_has_is_a_busy_one() {
        let (_place, _, program) = site("");
        let (one, two) = (File::open(&program).unwrap(), File::open(&program).unwrap());
        assert!(lock(&one).unwrap());
        assert!(!lock(&two).unwrap());
        // This descriptor stands for a path only, and takes no lock.
        #[cfg(target_os = "linux")]
        {
            let mut path = File::options();
            let path = path.read(true).custom_flags(libc::O_PATH).open(&program);
            let e = lock(&path.unwrap()).unwrap_err();
            assert!(e.to_string().starts_with("cannot lock a copy: "), "{e}");
        }
    }

    #[test]
    fn testers_that_start_together_all_get_a_copy() {
        let (_place, dir, program) = site("tester");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..50 {
                        let own = Own::copy(&dir, &File::open(&program).unwrap()).unwrap();
                        assert_eq!(fs::read(own.path()).unwrap(), b"tester");
                    }
                });
            }
        });
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        // One that is gone is no error, and any other failure is.
        remove(&dir.join("tester-Gone01.kept")).unwrap();
        remove(&dir).unwrap_err();
    }
}
