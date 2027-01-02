//! Which process of this host runs which build (hgl-ai#4955, before that hgl-ai#1122).
//!
//! A builder that has stopped finishes its builds while the next one runs new ones, and both
//! use the same root. In `<root>/live` each process holds a file of its own for its life, and
//! one for each build that it runs, named by the build's ID and with the name of the
//! process's file in it. All are held with `flock`, which goes with the process, so a crash
//! leaves nothing that looks live. Whoever lets a build go empties its file first: one that
//! still names its process was left by a process that is gone. The files of such a process
//! and of its builds stay until its commands are ended ([`Live::forget`], [`Left`]), also
//! over a crash meanwhile.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::lock::{self, FileLock, Look};

/// How the name of a process's file begins; its pid and a number follow.
const PROCESS: &str = "process.";
/// More than any name of a process's file.
const NAME_BYTES: u64 = 256;

// new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
fn dir(root: &Path) -> PathBuf {
    root.join("live")
}

/// The pid in the name of a process's file.
pub fn pid(process: &str) -> Option<u32> {
    let (pid, number) = process.strip_prefix(PROCESS)?.split_once('.')?;
    // The name can come from a file, and becomes a path.
    number.parse::<u64>().ok()?;
    pid.parse().ok()
}

fn check_job(id: &str) -> Result<(), String> {
    let b = id.as_bytes();
    let ok = b.len() == 22
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 15 => *c == b'-',
            0..=14 => c.is_ascii_digit(),
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        });
    if ok {
        Ok(())
    } else {
        Err(format!("invalid job id {id:?}"))
    }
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
pub struct Others {
    pub processes: Vec<String>,
    /// The processes that are gone and whose commands nobody has ended yet.
    pub gone: Vec<String>,
    pub builds: Vec<Held>,
}

/// A build that another process runs.
pub struct Held {
    pub build: String,
    path: PathBuf,
    // Open from the first look on: a file that another reader removes later still says
    // how its process let it go.
    file: File,
}

/// The file of a build whose process is gone, or is going, and did not let it go itself.
/// Dropped, it stays for the next look.
pub struct Left {
    /// The name of that process.
    pub process: String,
    path: PathBuf,
    lock: FileLock,
}

impl Left {
    /// Remove the file. Only once the commands of the process are ended.
    pub fn remove(self) -> io::Result<()> {
        drop_stale(&self.path, &self.lock)
    }
}

impl Held {
    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    /// Wait until no process holds it. `None`: its process has let it go, and the file is
    /// removed.
    pub async fn released(self) -> io::Result<Option<Left>> {
        lock::apart(move || {
            let lock = FileLock::lock_open(self.file, &self.path)?;
            let process = lock.read(NAME_BYTES)?.trim().to_owned();
            if process.is_empty() {
                drop_stale(&self.path, &lock)?;
                return Ok(None);
            }
            Ok(Some(Left {
                process,
                path: self.path,
                lock,
            }))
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

/// What a look at a file finds.
enum Found {
    Nothing,
    Held(File),
    /// Nobody held it. This look does now.
    Stale(FileLock),
}

fn look(path: &Path) -> io::Result<Found> {
    Ok(match FileLock::look(path)? {
        Look::Nothing => Found::Nothing,
        Look::Held(file) => Found::Held(file),
        Look::Free(stale) => Found::Stale(stale),
    })
}

// new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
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

// new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
/// Whether a builder of another process has `root` too.
pub fn shared(root: &Path) -> io::Result<bool> {
    let dir = dir(root);
    for name in names(&dir)? {
        let other = pid(&name).is_some_and(|pid| pid != std::process::id());
        if other && matches!(look(&dir.join(name))?, Found::Held(_)) {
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
        self.take_locked(id, &mut self.own())
    }

    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    fn take_locked(&self, id: &str, own: &mut Own) -> io::Result<bool> {
        // The ID becomes a file name, and `others` sees no other names.
        check_job(id).map_err(io::Error::other)?;
        if own.builds.contains_key(id) {
            return Ok(true);
        }
        let process = self.begun(own)?;
        let path = self.dir.join(id);
        let lock = loop {
            match FileLock::try_lock_removable(&path)? {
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

    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    /// A sweep after restart can have no original build lock. Cover its
    /// filesystem work too, without releasing an active job's lock.
    pub fn recovery<'a>(&'a self, id: &'a str) -> io::Result<impl Drop + 'a> {
        struct Guard<'a>(&'a Live, Option<&'a str>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.1 {
                    self.0.release(id);
                }
            }
        }
        let mut own = self.own();
        let new = !own.builds.contains_key(id);
        if !self.take_locked(id, &mut own)? {
            return Err(io::Error::other("another builder still holds the build"));
        }
        Ok(Guard(self, new.then_some(id)))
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

    /// Whether this process holds the build `id`.
    pub fn holds(&self, id: &str) -> bool {
        self.own().builds.contains_key(id)
    }

    /// Let the file of the build `id` go as the system does for a process that is killed.
    #[doc(hidden)]
    pub fn lose(&self, id: &str) {
        drop(self.own().builds.remove(id).expect("it is held"));
    }

    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    /// What other processes hold now, and which of them are gone. The file of a build that
    /// nobody holds is removed, unless its process still held its own file: the system lets
    /// the files of a killed process go one after the other, and the look can come between.
    /// Such a build counts as held, so that its process is waited for first.
    pub fn others(&self) -> io::Result<Others> {
        let own = self.own();
        let mut others = Others::default();
        let mut stale = Vec::new();
        for name in names(&self.dir)? {
            let process = pid(&name).is_some();
            let mine = match &own.process {
                Some((own, _)) if process => *own == name,
                _ => own.builds.contains_key(&name),
            };
            if mine || !process && check_job(&name).is_err() {
                continue;
            }
            let path = self.dir.join(&name);
            match look(&path)? {
                Found::Nothing => {}
                Found::Held(_) if process => others.processes.push(name),
                Found::Stale(_) if process => others.gone.push(name),
                Found::Held(file) => {
                    let build = name;
                    others.builds.push(Held { build, path, file });
                }
                Found::Stale(lock) => stale.push((name, path, lock)),
            }
        }
        for (build, path, lock) in stale {
            // The process of any other is in `gone`, or its commands are ended already.
            let process = lock.read(NAME_BYTES)?;
            if others.processes.iter().any(|name| name == process.trim()) {
                let file = lock.into_file()?;
                others.builds.push(Held { build, path, file });
            } else {
                drop_stale(&path, &lock)?;
            }
        }
        // The system has given its pid to another builder, so nothing of it is left, and
        // the commands with that pid are the other one's.
        let living: Vec<_> = others.processes.iter().map(|name| pid(name)).collect();
        others.gone.retain(|name| !living.contains(&pid(name)));
        Ok(others)
    }

    /// Remove the file of `process`, which is gone and whose commands are ended.
    pub fn forget(&self, process: &str) {
        if pid(process).is_none() {
            return;
        }
        let path = self.dir.join(process);
        let gone = FileLock::try_lock_existing(&path)
            .and_then(|stale| stale.map_or(Ok(()), |stale| drop_stale(&path, &stale)));
        if let Err(error) = gone {
            // The next start finds it, and nothing more of that process.
            tracing::warn!(%process, %error, "cannot remove the file of an ended builder");
        }
    }

    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    /// Wait until the process whose file has the name `process` is gone.
    pub async fn ended(&self, process: &str) -> io::Result<()> {
        // From a file, so not every name is a process's.
        if pid(process).is_none() {
            return Ok(());
        }
        let path = self.dir.join(process);
        lock::apart(move || FileLock::lock_existing(&path).map(drop)).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;

    const A: &str = "20261205-100000-aaaaaa";
    const B: &str = "20261205-100001-bbbbbb";

    fn builds(live: &Live) -> Vec<String> {
        let others = live.others().unwrap();
        others.builds.into_iter().map(|held| held.build).collect()
    }

    /// Two registries on one root stand for two processes.
    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    #[test]
    fn each_process_sees_only_what_the_others_hold() {
        let d = OwnedDir::new("kit-live").unwrap();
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

    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    #[test]
    fn a_build_file_that_nobody_holds_is_removed_and_any_other_stays() {
        let d = OwnedDir::new("kit-live").unwrap();
        let place = |name: &str| dir(d.path()).join(name);
        let live = Live::new(d.path());
        live.begin().unwrap();
        for name in [A, "process.1.0", "notes"] {
            std::fs::write(place(name), "process.1.0").unwrap();
        }
        assert!(!shared(d.path()).unwrap());
        // It is known until its commands are ended, also after a crash meanwhile.
        for _ in 0..2 {
            let others = live.others().unwrap();
            assert!(others.processes.is_empty() && others.builds.is_empty());
            assert_eq!(others.gone, ["process.1.0"]);
        }
        assert!(!place(A).exists() && place("notes").exists());
        // Another builder has the pid by now.
        let again = FileLock::lock_file(&place("process.1.1")).unwrap();
        let others = live.others().unwrap();
        assert_eq!(others.processes, ["process.1.1"]);
        assert!(others.gone.is_empty());
        live.forget("process.1.1");
        assert!(place("process.1.1").exists(), "it is held");
        drop(again);
        live.forget("process.1.0");
        live.forget("notes");
        assert!(!place("process.1.0").exists() && place("notes").exists());
    }

    /// The look comes between the two files of a process that is being killed.
    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    #[tokio::test]
    async fn a_build_counts_as_held_until_its_dying_process_is_gone() {
        let d = OwnedDir::new("kit-live").unwrap();
        let (old, new) = (Live::new(d.path()), Live::new(d.path()));
        assert!(old.take(A).unwrap() && old.take(B).unwrap());
        old.lose(A);
        // Another look changes nothing: the file stays until somebody follows the build.
        assert_eq!(new.others().unwrap().builds.len(), 2);
        let mut others = new.others().unwrap();
        assert!(others.gone.is_empty());
        let process = others.processes.pop().unwrap();
        let at = others.builds.iter().position(|held| held.build == A);
        let held = others.builds.remove(at.unwrap());
        let left = held.released().await.unwrap().unwrap();
        assert_eq!(left.process, process);
        // Its follower is cut off before the commands are ended.
        drop(left);
        let mut others = new.others().unwrap();
        let at = others.builds.iter().position(|held| held.build == A);
        let held = others.builds.remove(at.unwrap());
        let left = held.released().await.unwrap().unwrap();
        left.remove().unwrap();
        let mut ended = Box::pin(new.ended(&process));
        assert!(futures::poll!(&mut ended).is_pending());
        // The other order: its own file goes first.
        old.own().process = None;
        ended.await.unwrap();
        let others = new.others().unwrap();
        assert_eq!(others.gone, [process]);
        assert_eq!(others.builds.len(), 1);
        assert_eq!(others.builds[0].build, B);
    }

    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    #[test]
    fn only_the_id_of_a_build_names_a_file() {
        let d = OwnedDir::new("kit-live").unwrap();
        let live = Live::new(d.path());
        std::fs::write(d.path().join("other"), "data").unwrap();
        for id in ["../other", "notes", "process.1.0", ""] {
            assert!(live.take(id).is_err(), "{id}");
        }
        assert_eq!(std::fs::read(d.path().join("other")).unwrap(), b"data");
        assert!(!dir(d.path()).exists());
    }

    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    #[test]
    fn only_the_whole_name_of_a_process_names_its_file() {
        let d = OwnedDir::new("kit-live").unwrap();
        let live = Live::new(d.path());
        assert_eq!(pid("process.12.3"), Some(12));
        let other = d.path().join("other");
        std::fs::write(&other, "data").unwrap();
        // So that the path leads to `other`.
        std::fs::create_dir_all(dir(d.path()).join("process.1.0")).unwrap();
        for name in [
            "process.1.0/../../other",
            "process.1.x",
            "process.1.",
            "process.1",
        ] {
            assert_eq!(pid(name), None, "{name}");
            live.forget(name);
        }
        assert!(other.exists());
    }

    /// The end of a process is told from a build that it let go, also by the second of two
    /// that wait: the first one removes the file.
    // new-copy: exception: hgl-ai#8860 leaves the builder's copy for its own adoption change.
    #[tokio::test]
    async fn a_wait_for_a_build_says_whether_its_process_let_it_go() {
        let d = OwnedDir::new("kit-live").unwrap();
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
        // Side by side: the first of two has the file until it removes it.
        let waits = waits.into_iter().map(|(build, wait)| {
            let process = &process;
            async move {
                let left = wait.await.unwrap();
                let name = left.as_ref().map(|left| &left.process);
                assert_eq!(name, (build == B).then_some(process), "{build}");
                if let Some(left) = left {
                    left.remove().unwrap();
                }
            }
        });
        futures::future::join_all(waits).await;
        assert!(next.take(B).unwrap());
    }
}
