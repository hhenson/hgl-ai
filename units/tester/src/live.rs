//! The runs a tester executes now, on this host's disk, backed by
//! [`hgl_ai_kit::standby::live::Live`] (`<root>/live`).
//!
//! Tester-specific state that the kit's job files do not carry lives beside each job
//! file in `<root>/live`: `.beside-<id>` (compatibility token for concurrent rolls) and
//! `.done-<id>` (steps ended while the verdict still retries publication).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hgl_ai_kit::standby::{FileLock as KitLock, live as kit};

/// Prefix of the sidecar holding what a tester needs in common with a peer (`Lane::beside`).
pub(crate) const BESIDE: &str = ".beside-";
/// Prefix of the sidecar stating that nothing of a run executes any more.
pub(crate) const DONE: &str = ".done-";

pub struct Live {
    inner: kit::Live,
    dir: PathBuf,
    /// Pre-T1 `<root>/logs.live`, checked read-only so a roll crossing the two formats waits
    /// for any run held by an older tester without stopping it.
    legacy_dir: PathBuf,
    beside: String,
}

/// One run of this process, registered until dropped.
pub struct Run {
    live: Arc<Live>,
    id: String,
}

/// What other testers of the host are running now.
#[derive(Default)]
pub struct Others {
    /// Run id to the PID executing it (0 when unknown).
    pub runs: BTreeMap<String, u32>,
    /// Run id to what the process that has it states in `.beside-<id>`.
    pub beside: BTreeMap<String, String>,
    /// Kit handles for waiting on each run's release.
    pub held: Vec<kit::Held>,
    /// Gone processes whose files can be forgotten once commands are cleared.
    pub gone: Vec<String>,
    /// Run IDs still held in pre-T1 `<root>/logs.live`.
    pub legacy: Vec<String>,
}

impl Others {
    /// The outgoing process, where one runs anything: its PID and its runs.
    pub fn outgoing(&self) -> Option<(u32, u32)> {
        let pid = self.runs.values().copied().max()?;
        Some((pid, self.runs.len() as u32))
    }
}

impl Live {
    /// The registry of the tester whose logs are in `logs` (`<root>/logs`).
    pub fn new(logs: &Path) -> Arc<Live> {
        Self::stating(logs, String::new())
    }

    /// The same. Each run of this process states `beside` in its sidecar.
    pub fn stating(logs: &Path, beside: String) -> Arc<Live> {
        let root = logs.parent().unwrap_or(logs);
        Arc::new(Live {
            inner: kit::Live::new(root),
            dir: root.join("live"),
            legacy_dir: logs.with_extension("live"),
            beside,
        })
    }

    /// The registry's directory, `<root>/live`, where task fences and end markers live too.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn beside_file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{BESIDE}{id}"))
    }

    fn done_file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{DONE}{id}"))
    }

    /// Lock file used by pre-T1 testers in `<root>/logs.live` (`.lock-<id>` on Windows,
    /// `<id>` on Unix).
    fn legacy_lock(&self, id: &str) -> PathBuf {
        #[cfg(windows)]
        {
            self.legacy_dir.join(format!(".lock-{id}"))
        }
        #[cfg(not(windows))]
        {
            self.legacy_dir.join(id)
        }
    }

    /// Hold run `id` for this process.
    pub fn register(self: &Arc<Self>, id: &str, _seq: u64) -> io::Result<Run> {
        crate::build::check_build_id(id)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        if !self.inner.take(id)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("run {id} is held by another tester process"),
            ));
        }
        let _ = std::fs::remove_file(self.done_file(id));
        if !self.beside.is_empty()
            && let Err(e) = std::fs::write(self.beside_file(id), &self.beside)
        {
            self.inner.release(id);
            return Err(e);
        }
        Ok(Run {
            live: self.clone(),
            id: id.to_string(),
        })
    }

    /// What each run of this process states of it.
    pub fn stated(&self) -> &str {
        &self.beside
    }

    /// The runs other processes hold. Files no process holds are removed by the kit.
    pub fn others(&self) -> io::Result<Others> {
        let kit = self.inner.others()?;
        let pid = kit
            .processes
            .iter()
            .filter_map(|name| kit::pid(name))
            .max()
            .unwrap_or(0);
        let mut out = Others {
            gone: kit.gone,
            ..Others::default()
        };
        for held in kit.builds {
            let id = held.build.clone();
            if let Ok(text) = std::fs::read_to_string(self.beside_file(&id)) {
                let beside = text.trim();
                if !beside.is_empty() {
                    out.beside.insert(id.clone(), beside.to_owned());
                }
            }
            out.runs.insert(id, pid);
            out.held.push(held);
        }
        self.scan_legacy(&mut out)?;
        Ok(out)
    }

    /// Inspect pre-T1 `<root>/logs.live` for runs held by an outgoing older tester.
    /// None carry a current `beside` entry, so the new tester always waits for them.
    fn scan_legacy(&self, out: &mut Others) -> io::Result<()> {
        let entries = match std::fs::read_dir(&self.legacy_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if crate::build::check_build_id(&id).is_err() || out.runs.contains_key(&id) {
                continue;
            }
            let data = entry.path();
            if KitLock::is_free(&self.legacy_lock(&id))? {
                continue;
            }
            let pid = std::fs::read_to_string(&data)
                .ok()
                .and_then(|t| {
                    t.lines()
                        .next()
                        .and_then(|l| l.strip_prefix("pid "))
                        .and_then(|p| p.trim().parse().ok())
                })
                .unwrap_or(0);
            out.runs.insert(id.clone(), pid);
            out.legacy.push(id);
        }
        Ok(())
    }

    /// Whether the process that has the run `id` states that nothing of it executes.
    pub fn has_ended(&self, id: &str) -> bool {
        self.done_file(id).try_exists().unwrap_or(false)
    }

    /// Remove the file of a gone process once its commands are cleared.
    pub fn forget(&self, process: &str) {
        self.inner.forget(process);
    }

    /// Remove sidecars left for `id` after its holder ended or crashed.
    pub fn clear_sidecars(&self, id: &str) {
        let _ = std::fs::remove_file(self.done_file(id));
        let _ = std::fs::remove_file(self.beside_file(id));
    }

    /// Wait until the pre-T1 run `id` in `<root>/logs.live` is no longer held, without
    /// leaving behind a recreated empty file if the outgoing tester already removed it.
    pub async fn wait_legacy(&self, id: &str) -> io::Result<()> {
        if KitLock::is_free(&self.legacy_lock(id))? {
            return Ok(());
        }
        let data = self.legacy_dir.join(id);
        let lock = crate::lock::FileLock::wait(data.clone()).await?;
        if lock.is_at(&data) {
            let _ = std::fs::remove_file(&data);
        }
        drop(lock);
        Ok(())
    }

    /// Hold off a registration while pruning the output of `id`.
    pub fn try_idle<'a>(&'a self, id: &'a str) -> io::Result<impl Drop + 'a> {
        crate::build::check_build_id(id)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        if !KitLock::is_free(&self.legacy_lock(id))? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("run {id} is held by an earlier tester"),
            ));
        }
        self.inner.recovery(id)
    }

    /// Remove any unlocked `process.<own_pid>.*` file created by a short-lived `Live`.
    pub(crate) fn forget_own_idle(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let own = std::process::id();
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && kit::pid(&name) == Some(own)
            {
                self.inner.forget(&name);
            }
        }
    }
}

impl Run {
    /// State that nothing of this run executes any more.
    pub fn note_ended(&self) -> io::Result<()> {
        std::fs::write(self.live.done_file(&self.id), b"")
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.live.clear_sidecars(&self.id);
        self.live.inner.release(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "20261205-100000-aaaaaa";
    const B: &str = "20261205-100001-bbbbbb";

    /// Two registries on one root stand for two processes: each sees the other's runs,
    /// never its own, and a released run is gone for both.
    #[test]
    fn each_process_sees_only_the_others_runs() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("logs");
        let outgoing = Live::stating(&logs, "3 pool=true scratch=none".into());
        let incoming = Live::stating(&logs, "3 pool=true scratch=none".into());
        let a = outgoing.register(A, 1).unwrap();
        let b = incoming.register(B, 1).unwrap();
        let seen = incoming.others().unwrap();
        assert_eq!(
            seen.runs,
            BTreeMap::from([(A.to_string(), std::process::id())])
        );
        assert_eq!(
            seen.beside.get(A).map(String::as_str),
            Some("3 pool=true scratch=none")
        );
        assert_eq!(seen.outgoing(), Some((std::process::id(), 1)));
        assert_eq!(
            outgoing.others().unwrap().runs.keys().collect::<Vec<_>>(),
            [B]
        );
        assert!(incoming.register(A, 1).is_err(), "one process per run");
        drop(a);
        let seen = incoming.others().unwrap();
        assert!(seen.runs.is_empty());
        assert_eq!(seen.outgoing(), None);
        drop(b);
        assert!(!incoming.dir().join(A).exists());
        assert!(!incoming.dir().join(B).exists());
    }

    /// A file left by a process that is gone (no lock on it) is not a live run.
    #[test]
    fn a_file_nobody_holds_is_removed() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("logs");
        let live = Live::new(&logs);
        std::fs::create_dir_all(live.dir()).unwrap();
        std::fs::write(live.dir().join(A), "process.1.0").unwrap();
        assert!(live.others().unwrap().runs.is_empty());
        assert!(!live.dir().join(A).exists());
        live.register(A, 1).unwrap();
    }

    #[test]
    fn note_ended_and_clear_sidecars() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("logs");
        let live = Live::stating(&logs, "3 pool=false scratch=none".into());
        let run = live.register(A, 1).unwrap();
        assert!(!live.has_ended(A));
        run.note_ended().unwrap();
        assert!(live.has_ended(A));
        drop(run);
        assert!(!live.has_ended(A));
        // A stale `.done-` left by a crash is cleared on re-registration.
        std::fs::write(live.done_file(A), b"").unwrap();
        assert!(live.has_ended(A));
        let _again = live.register(A, 1).unwrap();
        assert!(!live.has_ended(A));
    }

    /// A pre-T1 run in `<root>/logs.live` is seen as incompatible until its lock goes, and
    /// waiting on a gone file leaves no recreated file behind.
    #[tokio::test]
    async fn legacy_runs_in_logs_live_are_seen_as_incompatible() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("logs");
        let legacy = logs.with_extension("live").join(A);
        let held = crate::lock::FileLock::try_lock(&legacy).unwrap().unwrap();
        held.rewrite(b"pid 42\n# beside 2 pool=true scratch=none\n")
            .unwrap();
        let live = Live::stating(&logs, "3 pool=true scratch=none".into());
        let seen = live.others().unwrap();
        assert_eq!(seen.runs, BTreeMap::from([(A.to_string(), 42)]));
        assert!(!seen.beside.contains_key(A));
        assert_eq!(seen.legacy, [A]);
        assert!(live.try_idle(A).is_err());

        let mut wait = Box::pin(live.wait_legacy(A));
        assert!(futures::poll!(&mut wait).is_pending());
        let _ = std::fs::remove_file(&legacy);
        drop(held);
        wait.await.unwrap();
        assert!(!legacy.exists());
        let seen = live.others().unwrap();
        assert!(seen.runs.is_empty());
        assert!(seen.legacy.is_empty());

        // Calling wait_legacy after the file is already gone recreates nothing.
        live.wait_legacy(A).await.unwrap();
        assert!(!legacy.exists());
    }
}
