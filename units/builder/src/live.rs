//! Which process of this host runs which build (hgl-ai#4955, before that hgl-ai#1122).
//!
//! A builder that has stopped finishes its builds while the next one runs new ones, and both
//! use the same root. In `<root>/live` each process holds a file of its own for its life, and
//! one for each build that it runs, named by the build's ID and with the name of the
//! process's file in it. All are held with `flock`, which goes with the process, so a crash
//! leaves nothing that looks live. Whoever lets a build go empties its file first: one that
//! still names its process was left by a process that is gone.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::lock::{self, FileLock};

/// How the name of a process's file begins; its pid and a number follow.
const PROCESS: &str = "process.";
/// More than any name of a process's file.
const NAME_BYTES: u64 = 256;

fn dir(root: &Path) -> PathBuf {
    root.join("live")
}

/// The pid in the name of a process's file.
pub(crate) fn pid(process: &str) -> Option<u32> {
    let (pid, _) = process.strip_prefix(PROCESS)?.split_once('.')?;
    pid.parse().ok()
}

/// The files that this process holds.
pub struct Live {
    dir: PathBuf,
    own: Mutex<Own>,
}

#[derive(Default)]
struct Own {
    /// The process's own file, from its first use on.
    process: Option<(String, FileLock)>,
    builds: BTreeMap<String, FileLock>,
}

/// What other processes hold.
#[derive(Default)]
pub(crate) struct Others {
    pub(crate) processes: Vec<String>,
    pub(crate) builds: Vec<Held>,
}

/// A build that another process runs.
pub(crate) struct Held {
    pub(crate) build: String,
    path: PathBuf,
    // Open from the first look on: a file that another reader removes later still says
    // how its process let it go.
    file: File,
}

impl Held {
    /// Wait until no process holds it. The name of its process, if that is gone and did not
    /// let it go itself.
    pub(crate) async fn released(self) -> io::Result<Option<String>> {
        lock::apart(move || {
            let lock = FileLock::lock_open(self.file)?;
            let process = lock.read(NAME_BYTES)?.trim().to_owned();
            drop_stale(&self.path, &lock)?;
            Ok(Some(process).filter(|name| !name.is_empty()))
        })
        .await?
    }
}

/// Remove the file `path`, which `lock` holds and no other process did.
fn drop_stale(path: &Path, lock: &FileLock) -> io::Result<()> {
    if !lock.is_at(path) {
        return Ok(());
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The file `path` if another process holds it. One that nobody holds is removed.
fn held(path: &Path) -> io::Result<Option<File>> {
    let mut file = lock::open_existing(path)?;
    match FileLock::try_file(&mut file)? {
        Some(stale) => {
            drop_stale(path, &stale)?;
            Ok(None)
        }
        None => Ok(file),
    }
}

/// The names of the files here. None before the first use.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        names.extend(entry?.file_name().into_string().ok());
    }
    Ok(names)
}

/// Whether a builder of another process has `root` too.
pub(crate) fn shared(root: &Path) -> io::Result<bool> {
    let dir = dir(root);
    for name in names(&dir)? {
        let other = pid(&name).is_some_and(|pid| pid != std::process::id());
        if other && held(&dir.join(name))?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Live {
    pub fn new(root: &Path) -> Live {
        Live {
            dir: dir(root),
            own: Mutex::default(),
        }
    }

    fn own(&self) -> MutexGuard<'_, Own> {
        self.own.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hold the file of this process, before its first command, until it ends.
    pub fn begin(&self) -> io::Result<()> {
        self.begun(&mut self.own()).map(drop)
    }

    fn begun(&self, own: &mut Own) -> io::Result<String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if let Some((name, _)) = &own.process {
            return Ok(name.clone());
        }
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("{PROCESS}{}.{n}", std::process::id());
        let lock = FileLock::lock_file(&self.dir.join(&name))?;
        own.process = Some((name.clone(), lock));
        Ok(name)
    }

    /// Hold the build `id` until [`Live::release`]. `false`: another process has it.
    pub fn take(&self, id: &str) -> io::Result<bool> {
        let mut own = self.own();
        if own.builds.contains_key(id) {
            return Ok(true);
        }
        let process = self.begun(&mut own)?;
        let path = self.dir.join(id);
        let lock = loop {
            match FileLock::try_lock(&path)? {
                // Another process has removed the stale file between the open and the lock.
                Some(lock) if !lock.is_at(&path) => {}
                Some(lock) => break lock,
                None => return Ok(false),
            }
        };
        lock.rewrite(process.as_bytes())?;
        own.builds.insert(id.to_owned(), lock);
        Ok(true)
    }

    /// Let the build `id` go: its result is stated and its checkout is free, or it is in the
    /// queue again. Nothing happens for one that this process does not hold.
    pub fn release(&self, id: &str) {
        let Some(lock) = self.own().builds.remove(id) else {
            return;
        };
        // One that still names this process is taken for one that it left. The next process
        // then waits for the end of this one before it looks at the build.
        let gone = lock
            .rewrite(b"")
            .and_then(|()| drop_stale(&self.dir.join(id), &lock));
        if let Err(error) = gone {
            tracing::warn!(%id, %error, "cannot remove the file of an ended build");
        }
    }

    /// What other processes hold now. What nobody holds is removed.
    pub(crate) fn others(&self) -> io::Result<Others> {
        let own = self.own();
        let mut others = Others::default();
        for name in names(&self.dir)? {
            let process = pid(&name).is_some();
            let mine = match &own.process {
                Some((own, _)) if process => *own == name,
                _ => own.builds.contains_key(&name),
            };
            if mine || !process && crate::build::check_build_id(&name).is_err() {
                continue;
            }
            let path = self.dir.join(&name);
            let Some(file) = held(&path)? else {
                continue;
            };
            if process {
                others.processes.push(name);
            } else {
                let build = name;
                others.builds.push(Held { build, path, file });
            }
        }
        Ok(others)
    }

    /// Wait until the process whose file has the name `process` is gone.
    pub(crate) async fn ended(&self, process: &str) -> io::Result<()> {
        // From a file, so not every name is a process's.
        if pid(process).is_none() {
            return Ok(());
        }
        let path = self.dir.join(process);
        lock::apart(move || match FileLock::lock_existing(&path)? {
            Some(lock) => drop_stale(&path, &lock),
            None => Ok(()),
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "20261205-100000-aaaaaa";
    const B: &str = "20261205-100001-bbbbbb";

    fn builds(live: &Live) -> Vec<String> {
        let others = live.others().unwrap();
        others.builds.into_iter().map(|held| held.build).collect()
    }

    /// Two registries on one root stand for two processes.
    #[test]
    fn each_process_sees_only_what_the_others_hold() {
        let d = tempfile::tempdir().unwrap();
        let (old, new) = (Live::new(d.path()), Live::new(d.path()));
        assert!(new.others().unwrap().processes.is_empty());
        assert!(old.take(A).unwrap() && old.take(A).unwrap());
        assert!(new.take(B).unwrap());
        assert!(!new.take(A).unwrap(), "one process for each build");
        assert_eq!(builds(&new), [A]);
        assert_eq!(builds(&old), [B]);
        let processes = new.others().unwrap().processes;
        assert_eq!(processes.len(), 1, "the old one alone");
        assert_eq!(pid(&processes[0]), Some(std::process::id()));
        // Not another process of the system.
        assert!(!shared(d.path()).unwrap());

        new.release(A);
        assert_eq!(builds(&new), [A], "it is not the new one's to let go");
        old.release(A);
        assert!(builds(&new).is_empty() && new.take(A).unwrap());
    }

    #[test]
    fn a_file_that_nobody_holds_is_removed_and_any_other_stays() {
        let d = tempfile::tempdir().unwrap();
        let place = |name: &str| dir(d.path()).join(name);
        let live = Live::new(d.path());
        live.begin().unwrap();
        for name in [A, "process.1.0", "notes"] {
            std::fs::write(place(name), "process.1.0").unwrap();
        }
        assert!(!shared(d.path()).unwrap());
        assert!(!place("process.1.0").exists());
        let others = live.others().unwrap();
        assert!(others.processes.is_empty() && others.builds.is_empty());
        assert!(!place(A).exists() && place("notes").exists());
    }

    /// The end of a process is told from a build that it let go, also by the second of two
    /// that wait: the first one removes the file.
    #[tokio::test]
    async fn a_wait_for_a_build_says_whether_its_process_let_it_go() {
        let d = tempfile::tempdir().unwrap();
        let old = Live::new(d.path());
        assert!(old.take(A).unwrap() && old.take(B).unwrap());
        let mut waits = Vec::new();
        for _ in 0..2 {
            let next = Live::new(d.path());
            let others = next.others().unwrap();
            assert_eq!(others.builds.len(), 2);
            for held in others.builds {
                waits.push((held.build.clone(), Box::pin(held.released())));
            }
            let process = others.processes[0].clone();
            assert_eq!(others.processes.len(), 1);
            let mut ended = Box::pin(async move { next.ended(&process).await });
            assert!(futures::poll!(&mut ended).is_pending());
        }
        for (_, wait) in &mut waits {
            assert!(futures::poll!(wait).is_pending());
        }
        old.release(A);
        let process = old.own().process.as_ref().unwrap().0.clone();
        let next = Live::new(d.path());
        let mut ended = Box::pin(next.ended(&process));
        assert!(futures::poll!(&mut ended).is_pending());
        // As the kernel does for a process that is killed.
        drop(old);
        ended.await.unwrap();
        for (build, wait) in waits {
            let left = wait.await.unwrap();
            assert_eq!(left, (build == B).then(|| process.clone()), "{build}");
        }
        assert!(next.take(B).unwrap());
    }
}
