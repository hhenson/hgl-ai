//! The tester's own program, kept for the steps that start by it (hgl-ai#6190).
//!
//! A packed step starts by this program inside cap. A roll puts another version at the
//! path that it came from, while the old tester still has steps to start. So each tester
//! starts its steps from a copy of what it is itself.
use std::{fs::File, io, path::Path};
use tempfile::TempPath;

/// A copy, held with `flock` for as long as this is there: also a tester that is killed
/// lets it go.
pub struct Own {
    path: TempPath,
    _held: File,
}

/// What this process runs, also where its file has been replaced since.
fn running() -> io::Result<File> {
    if cfg!(target_os = "linux") {
        File::open("/proc/self/exe")
    } else {
        File::open(std::env::current_exe()?)
    }
}

impl Own {
    /// Keep a copy in `dir`. To be called before anything else starts here: a child that is
    /// forked meanwhile has the copy open to write, and then it cannot run.
    pub fn keep(dir: &Path) -> io::Result<Self> {
        Self::copy(dir, running()?)
    }

    fn copy(dir: &Path, mut program: File) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        std::fs::create_dir_all(dir)?;
        let dir = dir.canonicalize()?;
        drop_stale(&dir)?;
        loop {
            let mut copy = tempfile::Builder::new()
                .prefix("tester-")
                .tempfile_in(&dir)?;
            io::Seek::rewind(&mut program)?;
            io::copy(&mut program, copy.as_file_mut())?;
            copy.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o500))?;
            // Nothing may have it open to write once it runs.
            let path = copy.into_temp_path();
            // Another tester that starts now can take it for a stale one, until it is held.
            let held = match File::open(&path) {
                Ok(held) => held,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if held.try_lock().is_ok() && held.metadata()?.nlink() > 0 {
                return Ok(Self { path, _held: held });
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Remove the copies that no tester holds.
fn drop_stale(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(e),
        };
        if file.try_lock().is_ok()
            && let Err(e) = std::fs::remove_file(&path)
            && !gone(&e)
        {
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_copy_stays_as_it_was_and_goes_once_no_tester_holds_it() {
        let place = tempfile::tempdir().unwrap();
        let (dir, program) = (place.path().join("program"), place.path().join("tester"));
        let copies = || fs::read_dir(&dir).unwrap().count();
        fs::write(&program, "old").unwrap();
        let old = Own::copy(&dir, File::open(&program).unwrap()).unwrap();

        // As a roll does it, and then a way back that ends without a file.
        fs::write(place.path().join("new"), "new").unwrap();
        fs::rename(place.path().join("new"), &program).unwrap();
        let new = Own::copy(&dir, File::open(&program).unwrap()).unwrap();
        fs::remove_file(&program).unwrap();
        assert_eq!(fs::read(old.path()).unwrap(), b"old");
        assert_eq!(fs::read(new.path()).unwrap(), b"new");
        assert_eq!(copies(), 2);

        // One that ends takes its copy with it, and one that is killed leaves it.
        drop(old);
        assert_eq!(copies(), 1);
        let left = dir.join("tester-left");
        fs::write(&left, "killed").unwrap();
        fs::write(&program, "next").unwrap();
        let next = Own::copy(&dir, File::open(&program).unwrap()).unwrap();
        assert!(!left.exists());
        assert_eq!(fs::read(new.path()).unwrap(), b"new");
        assert_eq!(fs::read(next.path()).unwrap(), b"next");
        assert_eq!(copies(), 2);
    }
}
