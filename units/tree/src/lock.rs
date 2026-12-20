//! V2 maintenance locks. A command owns the guard only while it changes
//! the claim. No prompt, process inheritance or stray reaping in this unit.
use crate::work_locks;
use std::fs::{File, OpenOptions};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

/// Left by bridges from before the move. Never use this file to identify processes.
pub const TURN_LOCK: &str = "turn.lock";

#[derive(Debug)]
pub struct FileLock {
    file: File,
    owner: File,
    #[cfg(test)]
    path: PathBuf,
}
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        let _ = self.owner.unlock();
    }
}
impl FileLock {
    /// A name outlives its checkout. Use only the two layout components, even
    /// for a tree that does not exist yet. Never unlink a lock file.
    fn turn_key(root: &Path, dir: &Path) -> std::io::Result<String> {
        use sha2::{Digest, Sha256};
        use std::path::Component::Normal;
        let invalid = || std::io::Error::other("expected a seat and task under work_root");
        let mut key = dir.strip_prefix(root).map_err(|_| invalid())?.components();
        let (Some(Normal(seat)), Some(Normal(task)), None) = (key.next(), key.next(), key.next())
        else {
            return Err(invalid());
        };
        // The layout accepts only ASCII. A Unicode alias such as the Kelvin
        // sign can otherwise resolve to the same checkout as an ASCII k.
        if !seat.as_encoded_bytes().is_ascii() || !task.as_encoded_bytes().is_ascii() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "turn lock names must be ASCII",
            ));
        }
        check_turn_dirs(dir)?;
        // Seat names are lowercase. Repository names allow mixed ASCII case
        // and even individual directories can have case folding enabled.
        let task = task.to_ascii_lowercase();
        let hash = hex::encode(
            Sha256::new()
                .chain_update(seat.to_ascii_lowercase().as_encoded_bytes())
                .chain_update(b"/")
                .chain_update(task.as_encoded_bytes())
                .finalize(),
        );
        Ok(hash)
    }

    fn open_turn(root: &Path, dir: &Path, wait: bool) -> std::io::Result<Option<Self>> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let hash = Self::turn_key(root, dir)?;
        let locks = work_locks::ensure(root)?;
        let path = locks.join(format!("turn-{hash}.lock"));
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(flags);
        let not_regular = || std::io::Error::other("the turn lock is not a regular file");
        let owner = options.open(path.with_extension("owner"))?;
        if !owner.metadata()?.is_file() {
            return Err(not_regular());
        }
        // A v3 owner is another short-lived command. Wait for it to publish
        // the user before judging retries or naming the winner. A v2 turn
        // can hold its lock throughout a session, so still inspect it once.
        if wait {
            owner.lock()?;
        } else if !try_flock(&owner)? {
            return Ok(None);
        }
        // Darwin can keep even the brief open-before-flock window out of lsof.
        #[cfg(target_os = "macos")]
        let flags = flags | libc::O_EXLOCK;
        let file = options.custom_flags(flags).open(&path).map_err(|e| {
            // Darwin rejects O_EXLOCK on a FIFO before fstat. Rust 1.98.1
            // classifies EOPNOTSUPP as Unsupported but misses Darwin's ENOTSUP.
            let unsupported = e.kind() == std::io::ErrorKind::Unsupported
                || (cfg!(target_os = "macos") && e.raw_os_error() == Some(libc::ENOTSUP));
            // Use the name only to explain a failed open, never to accept one.
            if unsupported && path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
                not_regular()
            } else {
                e
            }
        })?;

        if !file.metadata()?.is_file() {
            return Err(not_regular());
        }
        Ok(Some(Self {
            file,
            owner,
            #[cfg(test)]
            path,
        }))
    }
    fn inspect(root: &Path, dir: &Path, wait: bool) -> std::io::Result<Option<Self>> {
        let opened = Self::open_turn(root, dir, wait);
        #[cfg(target_os = "macos")]
        if matches!(&opened, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock) {
            return Ok(None);
        }
        let Some(lock) = opened? else { return Ok(None) };
        #[cfg(not(target_os = "macos"))]
        if !try_flock(&lock.file)? {
            return Ok(None);
        }
        Ok(Some(lock))
    }

    /// A non-blocking maintenance pass. Never change the previous input.
    pub fn try_turn(root: &Path, dir: &Path) -> std::io::Result<Option<Self>> {
        let Some(lock) = Self::inspect(root, dir, false)? else {
            return Ok(None);
        };

        if legacy_busy(dir)? {
            return Ok(None);
        }
        Ok(Some(lock))
    }
    /// While guarding an entire client, case variants share a guard but
    /// each checkout can have its own pre-transition lock.
    pub fn guard_turn(
        root: &Path,
        dir: &Path,
        held: &mut std::collections::BTreeMap<String, Self>,
    ) -> std::io::Result<bool> {
        use std::collections::btree_map::Entry;
        match held.entry(Self::turn_key(root, dir)?) {
            Entry::Occupied(_) => Ok(!legacy_busy(dir)?),
            Entry::Vacant(entry) => {
                let guard = match dir
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                {
                    Some(".tasks" | ".main") => Self::inspect(root, dir, true)?,
                    _ => Self::try_turn(root, dir)?,
                };
                let Some(lock) = guard else {
                    return Ok(false);
                };
                entry.insert(lock);
                Ok(true)
            }
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}
fn check_turn_dirs(dir: &Path) -> std::io::Result<()> {
    let dir = dir.components().as_path();
    let seat = dir.parent().expect("validated seat and task");
    for path in [seat, dir] {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{} must be a real directory", path.display()),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn legacy_busy(dir: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = dir.join(TURN_LOCK);
    match path.symlink_metadata() {
        Ok(m) if !m.is_file() => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
        _ => {}
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    Ok(file.metadata()?.is_file() && !try_flock(&file)?)
}

#[cfg(unix)]
fn try_flock(f: &File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: flock(2) on a descriptor this function borrows; no memory is shared.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(root: &Path, dir: &Path) -> FileLock {
        FileLock::try_turn(root, dir).unwrap().unwrap()
    }
    #[test]
    fn exclusive_until_dropped() {
        let d = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        let dir = d.path().join("w1/demo-7");
        let t = FileLock::try_turn(d.path(), &dir)
            .unwrap()
            .unwrap()
            .path()
            .to_owned();
        assert!(work_locks::is_turn_lock(
            t.file_name().unwrap().to_str().unwrap()
        ));
        assert_eq!(t.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!dir.exists());

        let held = start(d.path(), &dir);
        assert!(FileLock::try_turn(d.path(), &dir).unwrap().is_none());
        drop(held);
        let _again = start(d.path(), &dir);
    }
    #[test]
    fn a_kelvin_sign_alias_cannot_take_a_second_lock() {
        let root = tempfile::tempdir().unwrap();
        let _held = start(root.path(), &root.path().join("w1/k-7"));
        let alias = root.path().join("w1/\u{212a}-7");
        let error = FileLock::try_turn(root.path(), &alias).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn linked_seats_and_tasks_cannot_start_a_second_turn_in_one_directory() {
        use std::os::unix::fs::symlink;
        let work = tempfile::tempdir().unwrap();
        let root = work.path();
        let inbox = root.join("w1/_inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let held = start(root, &inbox);
        std::fs::write(held.path(), "first prompt").unwrap();
        std::fs::create_dir(root.join("w2")).unwrap();
        symlink(&inbox, root.join("w2/_inbox")).unwrap();
        symlink(root.join("w1"), root.join("w3")).unwrap();
        symlink(&inbox, root.join("w2/demo-7")).unwrap();
        for alias in ["w2/_inbox", "w3/_inbox", "w2/demo-7"] {
            let dir = root.join(alias);

            assert_eq!(
                FileLock::try_turn(root, &dir).unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(std::fs::read(held.path()).unwrap(), b"first prompt");
    }
    #[test]
    fn repository_case_variants_always_share_a_lock() {
        let root = tempfile::tempdir().unwrap();
        let mixed = root.path().join("w1/Demo-7-review");
        let lower = root.path().join("w1/demo-7-review");
        let held = start(root.path(), &mixed);
        let blocked = || FileLock::try_turn(root.path(), &lower).unwrap().is_none();
        assert!(blocked());
        std::fs::create_dir_all(&mixed).unwrap();
        assert!(blocked());
        std::fs::remove_dir(&mixed).unwrap();
        assert!(blocked());
        std::fs::create_dir(&lower).unwrap();
        assert!(blocked());
        drop(held);
    }

    // The holder is the command itself now. Process reaping stays with the bridge.
    #[test]
    fn replacing_the_checkout_does_not_replace_its_lock_or_its_holder() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("w1/demo-1");
        std::fs::create_dir_all(&dir).unwrap();
        let outside = d.path().join("outside");
        std::fs::write(&outside, "untouched").unwrap();
        let held = start(d.path(), &dir);
        std::fs::remove_dir(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(TURN_LOCK)).unwrap();
        assert!(FileLock::try_turn(d.path(), &dir).unwrap().is_none());
        let alias = d.path().join("w1/Demo-1");
        assert!(FileLock::try_turn(d.path(), &alias).unwrap().is_none());
        let path = held.path().to_owned();
        drop(held);
        let next = start(d.path(), &dir);
        assert_eq!(next.path(), path);
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "untouched");
    }

    #[test]
    fn only_a_held_legacy_file_blocks_the_new_lock() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("w1/_inbox");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join(TURN_LOCK);
        let target = d.path().join("outside");
        std::fs::write(&target, "untouched").unwrap();
        std::fs::hard_link(&target, &legacy).unwrap();
        let old = File::open(&legacy).unwrap();
        old.try_lock().unwrap();

        assert!(FileLock::try_turn(d.path(), &dir).unwrap().is_none());
        // A parallel fork can retain this fixture descriptor until exec.
        old.unlock().unwrap();
        let _lock = start(d.path(), &dir);

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        assert!(
            FileLock::try_turn(d.path(), &d.path().join("w2/_inbox"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn an_existing_turn_lock_that_is_a_fifo_is_refused_without_blocking() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("w1/demo-1");
        let p = FileLock::try_turn(d.path(), &dir)
            .unwrap()
            .unwrap()
            .path()
            .to_owned();
        std::fs::remove_file(&p).unwrap();
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo(3) on a NUL-terminated path in our own temporary directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(FileLock::try_turn(d.path(), &dir).map(|l| l.is_some()));
        });
        let r = rx.recv().expect("returned without waiting for a writer");
        let error = r.unwrap_err();
        if cfg!(target_os = "macos") {
            assert_eq!(error.to_string(), "the turn lock is not a regular file");
        }
    }
}
