//! The records of the commands a lane starts (docs/build.md §2b, BUILD-19): one record for
//! each command that can change the executor, written before the command starts and
//! removed once it has ended and its container is empty.
//!
//! A record is three files: `<nonce>.lock`, which the process that started the command
//! holds with `flock` until then, `<nonce>.json`, the record itself, only ever
//! replaced whole (written beside it and renamed), so a reader never sees a torn one,
//! and `<nonce>.out`, where the command's cap reports. A fourth, `<nonce>.boot`, is a
//! successor's, for a record that does not say in which start of the host it ran. A
//! lock nobody holds is a former holder's: its owner is gone and its command may live
//! on. A lock with no record is a command that never started.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::lock::FileLock;

/// What holds a recorded command's descendants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Container {
    /// A transient slice whose cgroup proves it empty (Linux): a step's.
    Slice { name: String },
    /// A transient scope in `slice`, whose cgroup proves it empty (Linux): any other
    /// command's.
    Scope { unit: String, slice: String },
    /// The nonce selects the inherited profile. Also record the gate
    /// identity for recovery before sandbox-exec installs that profile.
    #[cfg(target_os = "macos")]
    Profile {
        sid: u32,
        leader: u64,
        /// What the step reserves: the name is from when that was its cap.
        cap_bytes: u64,
    },
    /// The session the command leads; `None` until it started. `leader` is the
    /// leader's start token ([`crate::procs::Process::start_token`]): while that
    /// process lives, its session is the command's.
    Session {
        sid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leader: Option<u64>,
    },
}

impl Container {
    pub fn is_profile(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            matches!(self, Self::Profile { .. })
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
}

/// One recorded command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Also in the command's environment ([`crate::container::NONCE_ENV`]).
    pub nonce: String,
    /// What it is (`git`, `step`, `fetch`, ...), for the log.
    pub what: String,
    /// The process that started it.
    pub owner: u32,
    pub container: Container,
    /// Everything the command may write.
    pub roots: Vec<String>,
    /// The start of the host it ran in ([`crate::procs::boot_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    /// The slice its cap puts the command in, where it can (Linux).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice: Option<String>,
}

/// The records of one lane.
#[derive(Debug, Clone)]
pub struct Records {
    dir: PathBuf,
}

#[cfg(target_os = "macos")]
pub(crate) enum ProfileCheck {
    Covered,
    Paused,
    Unreadable(io::ErrorKind),
}

/// A record of this process's: removed with [`Held::remove`], else left for a successor
/// when dropped.
pub struct Held {
    lock: FileLock,
    dir: PathBuf,
    record: Record,
}

/// A record whose owner is gone, held by this process now.
pub struct Dead {
    pub(super) warned: std::sync::atomic::AtomicBool,
    /// `None`: only looked at ([`Records::seen`]).
    lock: Option<FileLock>,
    dir: PathBuf,
    nonce: String,
    /// `None` when it could not be read: its command and roots are unknown.
    pub record: Option<Record>,
    /// The file is there and has no data. A process that dies cannot leave that, as the
    /// file is renamed into place whole: only a host that went down can.
    blank: bool,
    /// The start of the host in which it ran, or was first found if the record does not
    /// say. With another one now, its command is gone.
    boot: Option<String>,
    /// The record itself names this start of the host, so its process ids are of now.
    current: bool,
}

/// Bound on a record's size.
const RECORD_BYTES: u64 = 64 << 10;

fn file(dir: &Path, nonce: &str, ext: &str) -> PathBuf {
    dir.join(format!("{nonce}.{ext}"))
}

// The lock stays in place while the JSON record is atomically updated.
// Both names outlive the command and are available to its successor.
#[cfg(target_os = "macos")]
fn profile_tree(dir: &Path, nonce: &str) -> io::Result<crate::procs::macos::StepTree> {
    let dir = dir.canonicalize()?;
    crate::procs::macos::StepTree::new(&file(&dir, nonce, "lock"), &file(&dir, nonce, "json"))
}

/// Write `record` as `<nonce>.json`, whole: beside it, then renamed into place.
fn publish(dir: &Path, record: &Record) -> io::Result<()> {
    let part = file(dir, &record.nonce, "part");
    std::fs::write(&part, serde_json::to_vec(record)?)?;
    std::fs::rename(&part, file(dir, &record.nonce, "json"))
}

impl Records {
    pub fn new(dir: PathBuf) -> Records {
        Records { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Hold a new record and write it.
    pub fn create(&self, record: Record) -> io::Result<Held> {
        self.create_with(record, FileLock::lock)
    }

    fn create_with(
        &self,
        record: Record,
        lock: impl FnMut(&Path) -> io::Result<FileLock>,
    ) -> io::Result<Held> {
        if !crate::container::valid_nonce(&record.nonce) {
            return Err(io::Error::other(
                "a record's nonce is 32 hexadecimal digits",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        // A look for dead records can find the file before it is locked, and then removes it
        // (hgl-ai#4955). The nonce is new, so nobody else holds it for long.
        let lock = crate::lock::lock_named(&file(&self.dir, &record.nonce, "lock"), lock)?;
        if let Err(e) = publish(&self.dir, &record) {
            let _ = std::fs::remove_file(file(&self.dir, &record.nonce, "part"));
            let _ = std::fs::remove_file(file(&self.dir, &record.nonce, "lock"));
            return Err(e);
        }
        Ok(Held {
            lock,
            dir: self.dir.clone(),
            record,
        })
    }

    /// The nonces that the files here name.
    fn nonces(&self) -> io::Result<std::collections::BTreeSet<String>> {
        let mut nonces = std::collections::BTreeSet::new();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(nonces),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let path = entry?.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if let (Some("lock" | "json" | "part" | "out" | "boot"), Some(stem)) =
                (ext, path.file_stem().and_then(|s| s.to_str()))
                && crate::container::valid_nonce(stem)
            {
                nonces.insert(stem.to_owned());
            }
        }
        Ok(nonces)
    }

    /// Every record as it is now, whoever holds it. Nothing is locked or changed: a lock
    /// taken here could hide the record from a builder that starts.
    /// One that cannot be looked at is an error: it may name any place.
    pub(crate) fn seen(&self) -> io::Result<Vec<Dead>> {
        let mut seen = Vec::new();
        for nonce in self.nonces()? {
            let json = file(&self.dir, &nonce, "json");
            if !json.try_exists()? {
                continue;
            }
            let found = self.look(nonce, None);
            // It can have been removed before it was read.
            if found.record.is_some() || json.try_exists()? {
                seen.push(found);
            }
        }
        Ok(seen)
    }

    fn look(&self, nonce: String, lock: Option<FileLock>) -> Dead {
        let json = file(&self.dir, &nonce, "json");
        let record = read(&json).ok().filter(|r: &Record| r.nonce == nonce);
        let blank =
            record.is_none() && std::fs::read(&json).is_ok_and(|data| data.iter().all(|b| *b == 0));
        let known = record.as_ref().and_then(|r| r.boot.clone());
        let here = crate::procs::boot_id();
        let current = known.is_some() && known == here;
        let noted = file(&self.dir, &nonce, "boot");
        let boot = known.or_else(|| match lock {
            Some(_) => first_seen(&noted, here),
            None => std::fs::read_to_string(&noted)
                .ok()
                .map(|seen| seen.trim().to_owned())
                .filter(|seen| !seen.is_empty()),
        });
        Dead {
            warned: Default::default(),
            boot,
            current,
            lock,
            dir: self.dir.clone(),
            nonce,
            record,
            blank,
        }
    }

    /// The records whose owner is gone, each held now. What a gone owner left before its
    /// command could start (a lock with no record, a part file) is removed.
    pub fn dead(&self) -> io::Result<Vec<Dead>> {
        let mut dead = Vec::new();
        for nonce in self.nonces()? {
            let lock_path = file(&self.dir, &nonce, "lock");
            let lock = match FileLock::try_lock(&lock_path)? {
                Some(l) if l.is_at(&lock_path) => l,
                // Held by its live owner, or removed and made again meanwhile.
                _ => continue,
            };
            let _ = std::fs::remove_file(file(&self.dir, &nonce, "part"));
            let json = file(&self.dir, &nonce, "json");
            if !json.try_exists()? {
                // Its command never started, or was proven gone.
                remove(&self.dir, &nonce, &lock)?;
                continue;
            }
            dead.push(self.look(nonce, Some(lock)));
        }
        Ok(dead)
    }

    /// Wait until nobody holds a record of the process `owner`, which has ended: the system
    /// lets its locks go one after the other. Those of the nonces `known` are this process's
    /// by now.
    pub(crate) fn let_go(
        &self,
        owner: u32,
        known: &std::collections::BTreeSet<String>,
    ) -> io::Result<()> {
        self.let_go_with(owner, known, FileLock::lock_existing)
    }

    fn let_go_with(
        &self,
        owner: u32,
        known: &std::collections::BTreeSet<String>,
        mut wait: impl FnMut(&Path) -> io::Result<Option<FileLock>>,
    ) -> io::Result<()> {
        // Two builders in one process are a test's.
        if owner == std::process::id() {
            return Ok(());
        }
        for nonce in self.nonces()? {
            let of_owner = |record: Record| record.owner == owner;
            if !known.contains(&nonce) && read(&file(&self.dir, &nonce, "json")).is_ok_and(of_owner)
            {
                wait(&file(&self.dir, &nonce, "lock"))?;
            }
        }
        Ok(())
    }

    /// Called under the pool gate *after* accounting for all live
    /// ledgers. A profile without its full charge fences admission until a
    /// restart if its owner is one of `living`, the processes that hold a ledger.
    /// That of any other owner pauses it until a takeover has proved the profile
    /// empty (hgl-ai#4955). Its own lock does not count: the takeover holds that.
    /// A torn usage file or unreadable charged record pauses admission
    /// until a subsequent check succeeds. Still check for uncovered profiles.
    #[cfg(target_os = "macos")]
    pub(crate) fn check_profiles(
        &self,
        charges: &std::collections::BTreeMap<String, u64>,
        missing_details: &std::collections::BTreeSet<u32>,
        living: &std::collections::BTreeSet<u32>,
        unmapped_full_hold: bool,
    ) -> io::Result<ProfileCheck> {
        let mut check = ProfileCheck::Covered;
        let entries = match std::fs::read_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(check),
            other => other?,
        };
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let record = match read(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                // A torn usage file can hide the nonce while its live
                // decimal hold still excludes every grant. Retry the read
                // under that hold, but keep checking readable records.
                Err(e)
                    if unmapped_full_hold
                        || path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .is_some_and(|nonce| charges.contains_key(nonce)) =>
                {
                    check = ProfileCheck::Unreadable(e.kind());
                    continue;
                }
                other => other?,
            };
            if let Container::Profile { cap_bytes, .. } = record.container
                && (path != file(&self.dir, &record.nonce, "json")
                    || charges.get(&record.nonce) != Some(&cap_bytes))
            {
                if missing_details.contains(&record.owner) || !living.contains(&record.owner) {
                    if matches!(check, ProfileCheck::Covered) {
                        check = ProfileCheck::Paused;
                    }
                    continue;
                }
                return Err(io::Error::other(format!(
                    "step profile still holds {cap_bytes} bytes, restart the builder for takeover"
                )));
            }
        }
        Ok(check)
    }

    /// How many records live processes hold now (this one's included).
    pub fn live(&self) -> io::Result<usize> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut n = 0;
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "lock")
                && path.exists()
                && FileLock::try_lock_existing(&path)?.is_none()
                && path.exists()
            {
                n += 1;
            }
        }
        Ok(n)
    }
}

/// The start of the host that the file names. If it names none it gets this one, `here`:
/// a later start then knows that the command was from before it.
fn first_seen(path: &Path, here: Option<String>) -> Option<String> {
    let seen = std::fs::read_to_string(path).unwrap_or_default();
    if !seen.trim().is_empty() {
        return Some(seen.trim().to_owned());
    }
    let here = here?;
    match std::fs::write(path, &here) {
        Ok(()) => Some(here),
        Err(error) => {
            tracing::warn!(%error, record = %path.display(), "cannot note the host's start");
            None
        }
    }
}

fn read(path: &Path) -> io::Result<Record> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(RECORD_BYTES)
        .read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Remove a record, its lock last: a reader never takes a lock whose record is going.
fn remove(dir: &Path, nonce: &str, _lock: &FileLock) -> io::Result<()> {
    for ext in ["json", "out", "boot", "lock"] {
        match std::fs::remove_file(file(dir, nonce, ext)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn runner_name(nonce: &str) -> String {
    format!(".step-runner-{nonce}")
}

fn remove_runner(record: &Record) -> io::Result<()> {
    if record.what == "step" {
        let name = runner_name(&record.nonce);
        if let Some(path) = record
            .roots
            .iter()
            .map(Path::new)
            .find(|path| path.file_name() == Some(name.as_ref()))
        {
            match std::fs::symlink_metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
                Ok(meta) if meta.is_dir() => {
                    super::local::remove_dir(path).map_err(|e| io::Error::other(e.into_reason()))?
                }
                Ok(_) => std::fs::remove_file(path)?,
            }
        }
    }
    Ok(())
}

impl Held {
    /// Keep the lock across retries, including when JSON unlink fails.
    pub(crate) fn try_remove(&self) -> io::Result<()> {
        remove_runner(&self.record)?;
        remove(&self.dir, &self.record.nonce, &self.lock)
    }

    /// Where the command's cap writes its messages, its result last. A successor can read
    /// there that cap finished, which a pipe to this process would not tell it.
    pub(crate) fn cap_report(&self) -> io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::File::options()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(file(&self.dir, &self.record.nonce, "out"))
    }

    #[cfg(target_os = "macos")]
    pub fn profile_tree(&self) -> io::Result<crate::procs::macos::StepTree> {
        profile_tree(&self.dir, &self.record.nonce)
    }

    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Record the runner's writable directory before creating it.
    pub(super) fn add_runner(&mut self, path: &Path) -> io::Result<()> {
        let mut next = self.record.clone();
        next.roots.push(path.display().to_string());
        publish(&self.dir, &next)?;
        self.record = next;
        Ok(())
    }

    /// Name the container once it is known (a session's id), the record replaced whole.
    pub fn set_container(&mut self, container: Container) -> io::Result<()> {
        let mut next = self.record.clone();
        next.container = container;
        publish(&self.dir, &next)?;
        self.record = next;
        Ok(())
    }

    /// Its cap has ended and does not say that the command has: from now on it is as a
    /// former holder's, still locked by this process.
    pub(crate) fn into_dead(self) -> Dead {
        Dead {
            warned: Default::default(),
            lock: Some(self.lock),
            dir: self.dir,
            nonce: self.record.nonce.clone(),
            blank: false,
            current: self.record.boot.is_some(),
            boot: self.record.boot.clone(),
            record: Some(self.record),
        }
    }

    /// The command has ended and its container is empty.
    pub fn remove(self) -> io::Result<()> {
        self.try_remove()
    }
}

impl Dead {
    #[cfg(target_os = "macos")]
    pub fn profile_tree(&self) -> io::Result<crate::procs::macos::StepTree> {
        profile_tree(&self.dir, &self.nonce)
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn path(&self) -> PathBuf {
        file(&self.dir, &self.nonce, "json")
    }

    /// The session that the record's cap leads, if its ids are this host's of now: after a
    /// restart another process can have both the pid and the start token. Where the record
    /// does not name the start of the host, the process must carry the nonce.
    pub(crate) fn session(&self) -> Option<crate::container::Session<'_>> {
        let Container::Session {
            sid: Some(sid),
            leader,
        } = self.record.as_ref()?.container
        else {
            return None;
        };
        let ours = self.current
            || crate::container::nonce_carriers(&self.nonce)
                .iter()
                .any(|p| p.pid() == sid);
        ours.then_some(crate::container::Session {
            sid,
            leader,
            nonce: &self.nonce,
        })
    }

    /// Whether its command never ran, or ran before the host started again. Then no
    /// process is its, whatever its ids say.
    pub(crate) fn past(&self) -> bool {
        let here = crate::procs::boot_id();
        let never = matches!(
            &self.record,
            Some(Record {
                // It never got its permit.
                container: Container::Session { sid: None, .. },
                ..
            })
        );
        never || self.blank || self.boot.is_some() && here.is_some() && self.boot != here
    }

    /// Whether cap says that it has ended its command and all that this started. On macOS
    /// cap gives its result only after a complete look that found none of them. On Linux
    /// its last look can be cut short, so the kernel must show too that the slice, in
    /// which cap ran it, is empty: `cgroups` is where to look. That cap itself is gone, or
    /// that no process carries the nonce, proves nothing. A gate that closed, or that was
    /// ended while it waited, never became cap, so nothing ran.
    pub(crate) fn finished(&self, cgroups: Option<&Path>) -> io::Result<bool> {
        use super::launch::{Gate, cap_result, past_gate};
        // Looked at first: after that nothing can open the gate.
        let gone = matches!(
            &self.record,
            Some(Record {
                container: Container::Session { sid: Some(sid), leader: Some(leader) },
                ..
            }) if crate::container::leader_gone(*sid, *leader)
        );
        let report = match std::fs::File::open(file(&self.dir, &self.nonce, "out")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            report => report?,
        };
        let report = match past_gate(report)? {
            (Gate::Closed, _) => return Ok(true),
            (Gate::Waiting, _) => return Ok(gone),
            (Gate::Open, report) => cap_result(report),
        };
        let slice = self.record.as_ref().and_then(|r| r.slice.as_deref());
        match (report, cgroups, slice) {
            (None, ..) => Ok(false),
            (Some(_), None, _) => Ok(true),
            // cap ignored a name that it does not take, and used another slice.
            (Some(in_scope), Some(root), Some(slice))
                if in_scope && crate::container::valid_slice(slice) =>
            {
                crate::container::slice_is_empty(root, slice)
            }
            _ => Ok(false),
        }
    }

    /// An interrupted read-only tree command has no cap report. Check the
    /// recorded owner, slice and every process in the recorded session.
    #[cfg(target_os = "linux")]
    pub(super) fn abandoned_tree_list(&self, cgroups: Option<&Path>) -> io::Result<bool> {
        let (
            Some(root),
            Some(Record {
                what,
                owner,
                roots,
                container:
                    Container::Session {
                        sid: Some(sid),
                        leader: Some(_),
                    },
                slice: Some(slice),
                ..
            }),
        ) = (cgroups, &self.record)
        else {
            return Ok(false);
        };
        if !self.current
            || self.lock.is_none()
            || what != "tree list"
            || !roots.is_empty()
            || *sid <= 1
            || i32::try_from(*sid).is_err()
            || !crate::procs::is_absent(*owner)
            || !crate::container::valid_slice(slice)
            || !crate::container::cgroups(root, |name| name == slice.as_str())?.is_empty()
        {
            return Ok(false);
        }
        Ok(crate::procs::table()?
            .iter()
            .all(|process| process.sid != *sid))
    }

    /// Whether the command may write outside each of the directories `others`.
    pub(crate) fn leaves(&self, others: &[String]) -> bool {
        self.record.as_ref().is_none_or(|record| {
            let within = |root: &String| others.iter().any(|o| Path::new(root).starts_with(o));
            !record.roots.iter().all(within)
        })
    }

    /// Whether the command may write in `dir`, or in something that holds it (anywhere,
    /// for `None`). One whose roots are unknown may write everywhere.
    pub(crate) fn touches(&self, dir: Option<&str>) -> bool {
        let (Some(record), Some(dir)) = (&self.record, dir) else {
            return true;
        };
        record
            .roots
            .iter()
            .any(|root| Path::new(root).starts_with(dir) || Path::new(dir).starts_with(root))
    }

    /// Its command has ended and its container is empty, or its roots are replaced.
    pub fn remove(&self) -> io::Result<()> {
        match &self.lock {
            Some(lock) => {
                if let Some(record) = &self.record {
                    remove_runner(record)?;
                }
                remove(&self.dir, &self.nonce, lock)
            }
            None => Err(io::Error::other("another process may hold this record")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(nonce: &str) -> Record {
        Record {
            nonce: nonce.into(),
            what: "git".into(),
            owner: std::process::id(),
            container: Container::Session {
                sid: None,
                leader: None,
            },
            roots: vec!["/w/jobs.1".into()],
            boot: None,
            slice: None,
        }
    }

    const A: &str = "0123456789abcdef0123456789abcdef";
    const B: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn a_held_record_is_live_and_a_dropped_one_is_a_former_holders() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().join("records"));
        assert!(records.dead().unwrap().is_empty());
        let mut a = records.create(record(A)).unwrap();
        a.set_container(Container::Session {
            sid: Some(42),
            leader: Some(7),
        })
        .unwrap();
        let b = records.create(record(B)).unwrap();
        assert_eq!(records.live().unwrap(), 2);
        assert!(records.dead().unwrap().is_empty(), "held records are live");
        b.remove().unwrap();
        assert_eq!(records.live().unwrap(), 1);
        // The owner stops without removing it: the record is a former holder's.
        a.cap_report().unwrap();
        drop(a);
        assert_eq!(records.live().unwrap(), 0);
        let dead = records.dead().unwrap();
        assert_eq!(dead.len(), 1);
        let r = dead[0].record.clone().unwrap();
        assert_eq!(
            r.container,
            Container::Session {
                sid: Some(42),
                leader: Some(7)
            }
        );
        assert_eq!(r.roots, ["/w/jobs.1"]);
        // Held by the taker: no second taker sees it meanwhile.
        assert!(records.dead().unwrap().is_empty());
        for d in dead {
            d.remove().unwrap();
        }
        assert!(records.dead().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(records.dir()).unwrap().count(), 0);
    }

    #[test]
    fn recovering_a_step_record_removes_its_runner_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().join("records"));
        let scratch = dir.path().join("scratch");
        let runner = scratch.join(runner_name(A));
        let mut step = record(A);
        step.what = "step".into();
        let mut held = records.create(step).unwrap();
        held.add_runner(&runner).unwrap();
        std::fs::create_dir_all(&runner).unwrap();
        std::fs::write(runner.join("temporary"), b"cap").unwrap();
        drop(held);

        let dead = records.dead().unwrap().pop().unwrap();
        dead.remove().unwrap();
        assert!(scratch.is_dir() && !runner.exists());
    }

    /// hgl-ai#4955: another builder's records are looked for while this one starts commands.
    #[test]
    fn a_new_record_outlives_a_look_that_found_its_lock_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().to_path_buf());
        let lock = file(dir.path(), A, "lock");
        let mut opened = 0;
        let made = records.create_with(record(A), |path| {
            // As `FileLock::lock` does it, with the look between the two steps.
            let mut open = std::fs::File::options();
            let new = open.create(true).truncate(false).read(true).write(true);
            let new = new.open(path)?;
            opened += 1;
            if opened == 1 {
                assert!(records.dead()?.is_empty());
                assert!(!path.exists(), "the look has removed it");
            }
            FileLock::lock_open(new)
        });
        let made = made.unwrap();
        assert_eq!(opened, 2);
        assert!(made.lock.is_at(&lock));
        assert!(records.dead().unwrap().is_empty());
        assert_eq!(records.live().unwrap(), 1);
    }

    /// The system lets the locks of a killed process go one after the other.
    #[test]
    fn the_records_of_a_process_that_is_gone_are_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().to_path_buf());
        let of = |nonce: &str, owner| Record {
            owner,
            ..record(nonce)
        };
        let gone = std::process::id() ^ 1;
        let mut last = Some(records.create(of(A, gone)).unwrap());
        let _other = records.create(of(B, gone ^ 2)).unwrap();
        let waited = records.let_go_with(gone, &Default::default(), |path| {
            assert_eq!(path, file(dir.path(), A, "lock"));
            assert!(records.dead()?.is_empty(), "a look now would miss it");
            drop(last.take());
            FileLock::lock_existing(path)
        });
        waited.unwrap();
        assert!(last.is_none());
        assert_eq!(records.dead().unwrap().len(), 1);
        // One that this process holds by now is not waited for.
        let known = [A.to_owned()].into();
        let none = |_: &Path| -> io::Result<Option<FileLock>> { panic!("it is known") };
        records.let_go_with(gone, &known, none).unwrap();
    }

    /// hgl-ai#3219: it is there, so it is neither left out nor removed.
    #[test]
    fn a_record_that_cannot_be_looked_at_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().to_path_buf());
        let json = dir.path().join(format!("{A}.json"));
        std::os::unix::fs::symlink(&json, &json).unwrap();
        assert!(records.seen().is_err());
        assert!(records.dead().is_err());
        assert!(json.symlink_metadata().is_ok());
    }

    #[test]
    fn a_torn_record_is_unknown_and_a_part_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().to_path_buf());
        std::fs::write(dir.path().join(format!("{A}.json")), b"\"nonce\" torn").unwrap();
        std::fs::write(dir.path().join(format!("{B}.part")), b"part").unwrap();
        std::fs::write(dir.path().join("other.txt"), b"").unwrap();
        let dead = records.dead().unwrap();
        assert_eq!(dead.len(), 1);
        assert!(dead[0].record.is_none());
        assert!(!dir.path().join(format!("{B}.part")).exists());
        assert!(dir.path().join("other.txt").exists());
        assert!(records.create(record("not-a-nonce")).is_err());
    }
}
