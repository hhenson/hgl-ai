//! The records of the commands a lane starts (docs/build.md §2b, BUILD-19): one record for
//! each command that can change the executor, written before the command starts and
//! removed once it has ended and its container is empty.
//!
//! A record is two files (a third, `<nonce>.boot`, is in [`first_seen`]): `<nonce>.lock`, which the process that started the command
//! holds with `flock` until then, and `<nonce>.json`, the record itself, only ever
//! replaced whole (written beside it and renamed), so a reader never sees a torn one. A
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
    /// Legacy gate records do not prove whether the command was permitted.
    Gate,
    /// Only cap setup is authorized. Replaced by Cap before the trusted
    /// inner launcher can receive its run permit.
    CapSetup,
    /// The cap supervisor owns the inner session, subreaper or profile.
    /// Its private result stream survives loss of the tester.
    Cap { pid: u32, leader: u64 },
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
    /// The start of the host that it ran in ([`hgl_ai_kit::way::boot_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
}

/// The records of one lane.
#[derive(Debug, Clone)]
pub struct Records {
    dir: PathBuf,
}

#[cfg(target_os = "macos")]
pub(crate) enum ProfileCheck {
    Covered,
    MissingDetails,
    Unreadable(io::ErrorKind),
}

/// A record of this process's: removed with [`Held::remove`], else left for a successor
/// when dropped.
pub struct Held {
    lock: FileLock,
    /// The directory, opened before the command starts: its loss needs no new file.
    order: std::fs::File,
    dir: PathBuf,
    record: Record,
}

/// A record whose owner is gone, held by this process now.
pub struct Dead {
    lock: FileLock,
    dir: PathBuf,
    nonce: String,
    /// `None` when it could not be read: its command and roots are unknown.
    pub record: Option<Record>,
    /// Whether its command ran before the host started again. Then no process is its.
    past: bool,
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

/// Write `<nonce>.<ext>` whole: beside it, then renamed into place. A failed write is
/// never renamed. The caller holds the record's lock.
fn replace(dir: &Path, nonce: &str, ext: &str, bytes: &[u8]) -> io::Result<()> {
    let part = file(dir, nonce, "part");
    let done =
        std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, file(dir, nonce, ext)));
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// Write `record` as `<nonce>.json`.
fn publish(dir: &Path, record: &Record) -> io::Result<()> {
    replace(dir, &record.nonce, "json", &serde_json::to_vec(record)?)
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
        if !crate::container::valid_nonce(&record.nonce) {
            return Err(io::Error::other(
                "a record's nonce is 32 hexadecimal digits",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        let order = std::fs::File::open(&self.dir)?;
        // Only a tester beside this one can have the new file, for a moment. It
        // takes it for one whose command never started and removes it (`Records::dead`).
        let path = file(&self.dir, &record.nonce, "lock");
        let lock = loop {
            let lock = FileLock::lock(&path)?;
            if lock.is_at(&path) {
                break lock;
            }
        };
        if let Err(e) = publish(&self.dir, &record) {
            let _ = std::fs::remove_file(file(&self.dir, &record.nonce, "lock"));
            return Err(e);
        }
        Ok(Held {
            lock,
            order,
            dir: self.dir.clone(),
            record,
        })
    }

    /// The records whose owner is gone, each held now. What a gone owner left before its
    /// command could start (a lock with no record, a part file) is removed.
    pub fn dead(&self) -> io::Result<Vec<Dead>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut nonces = std::collections::BTreeSet::new();
        for entry in entries {
            let path = entry?.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if let (Some("lock" | "json" | "part" | "boot" | "cap"), Some(stem)) =
                (ext, path.file_stem().and_then(|s| s.to_str()))
                && crate::container::valid_nonce(stem)
            {
                nonces.insert(stem.to_owned());
            }
        }
        let mut dead = Vec::new();
        for nonce in nonces {
            let lock_path = file(&self.dir, &nonce, "lock");
            let lock = match FileLock::try_lock(&lock_path)? {
                Some(l) if l.is_at(&lock_path) => l,
                // Held by its live owner, or removed and made again meanwhile.
                _ => continue,
            };
            let _ = std::fs::remove_file(file(&self.dir, &nonce, "part"));
            let json = file(&self.dir, &nonce, "json");
            if !json.exists() {
                // Its command never started, or was proven gone.
                remove(&self.dir, &nonce, &lock)?;
                continue;
            }
            let record = read(&json).ok().filter(|r: &Record| r.nonce == nonce);
            let past = if record.is_none() && blank(&json).unwrap_or(false) {
                // The file is renamed into place whole. So only a host that went down
                // leaves one without data. A cap that still lives shows otherwise.
                !cap_held(&file(&self.dir, &nonce, "cap"))
            } else {
                let here = hgl_ai_kit::way::boot_id();
                let ran = record.as_ref().and_then(|r| r.boot.clone());
                let ran = ran.or_else(|| first_seen(&self.dir, &nonce, here.clone()));
                ran.is_some() && here.is_some() && ran != here
            };
            dead.push(Dead {
                past,
                lock,
                dir: self.dir.clone(),
                nonce,
                record,
            });
        }
        Ok(dead)
    }

    /// Called under the pool gate *after* accounting for all live
    /// ledgers. A profile without its full charge fences admission until
    /// takeover has proved it empty, even if takeover already holds its lock.
    /// A torn usage file or unreadable charged record pauses admission
    /// until a subsequent check succeeds. Still check for uncovered profiles.
    #[cfg(target_os = "macos")]
    pub(crate) fn check_profiles(
        &self,
        charges: &std::collections::BTreeMap<String, u64>,
        missing_details: &std::collections::BTreeSet<u32>,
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
                if missing_details.contains(&record.owner) {
                    if matches!(check, ProfileCheck::Covered) {
                        check = ProfileCheck::MissingDetails;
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

/// Read a previously recorded boot id without creating or modifying files.
pub(crate) fn read_boot(dir: &Path, nonce: &str) -> Option<String> {
    let seen = std::fs::read_to_string(file(dir, nonce, "boot")).ok()?;
    let trimmed = seen.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// The start of the host in which a record that does not say it was first found, from the
/// file beside it. If that names none it gets this one, `here`: a later start then knows
/// that the command was from before it.
fn first_seen(dir: &Path, nonce: &str, here: Option<String>) -> Option<String> {
    if let Some(seen) = read_boot(dir, nonce) {
        return Some(seen);
    }
    let here = here?;
    if let Err(error) = replace(dir, nonce, "boot", here.as_bytes()) {
        tracing::warn!(%error, record = %file(dir, nonce, "boot").display(), "cannot note the host's start");
        return None;
    }
    Some(here)
}

/// Whether the file has no data: it is empty, or all zeros. One longer than a record can
/// be is not blank.
pub(crate) fn blank(path: &Path) -> io::Result<bool> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > RECORD_BYTES {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    file.take(RECORD_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes.iter().all(|b| *b == 0))
}

/// Whether a cap still holds its result file `path`. No file is not held. One that cannot
/// be checked counts as held.
pub(crate) fn cap_held(path: &Path) -> bool {
    match FileLock::try_lock_existing(path) {
        Ok(Some(_)) => false,
        // Held, or there is none.
        Ok(None) => path.try_exists().unwrap_or(true),
        Err(_) => true,
    }
}

pub(crate) fn read(path: &Path) -> io::Result<Record> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(RECORD_BYTES)
        .read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Remove a record, its lock last: a reader never takes a lock whose record is going.
fn remove(dir: &Path, nonce: &str, _lock: &FileLock) -> io::Result<()> {
    match std::fs::remove_file(file(dir, nonce, "json")) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let _ = std::fs::remove_file(file(dir, nonce, "cap"));
    let _ = std::fs::remove_file(file(dir, nonce, "boot"));
    match std::fs::remove_file(file(dir, nonce, "lock")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Held {
    pub fn evidence(&self) -> PathBuf {
        file(&self.dir, &self.record.nonce, "cap")
    }
    /// Keep the lock across retries, including when JSON unlink fails.
    pub(crate) fn try_remove(&self) -> io::Result<()> {
        remove(&self.dir, &self.record.nonce, &self.lock)
    }

    #[cfg(target_os = "macos")]
    pub fn profile_tree(&self) -> io::Result<crate::procs::macos::StepTree> {
        profile_tree(&self.dir, &self.record.nonce)
    }

    /// All the records among which this one is.
    pub(crate) fn records(&self) -> Records {
        Records::new(self.dir.clone())
    }

    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Name the container once it is known (a session's id), the record replaced whole.
    pub fn set_container(&mut self, container: Container) -> io::Result<()> {
        let mut next = self.record.clone();
        next.container = container;
        publish(&self.dir, &next)?;
        self.record = next;
        Ok(())
    }

    /// Nothing proves that the command has ended: leave the record to the next look. That
    /// is before or after the permit of another tester, never while it looks. Until `take`
    /// has locked the directory this tester keeps the record. `after` runs after dropping
    /// the record lock and before releasing the directory gate.
    pub(crate) fn lose(
        self,
        take: &dyn Fn(&std::fs::File) -> io::Result<bool>,
        pause: &dyn Fn(),
        after: impl FnOnce(),
    ) {
        let gate = FileLock::insist(self.order, take, pause);
        drop(self.lock);
        after();
        drop(gate);
    }

    /// The command has ended and its container is empty.
    pub fn remove(self) -> io::Result<()> {
        self.try_remove()
    }
}

impl Dead {
    pub(crate) fn nonce(&self) -> &str {
        &self.nonce
    }

    pub(crate) fn past(&self) -> bool {
        self.past
    }

    #[cfg(target_os = "macos")]
    pub fn profile_tree(&self) -> io::Result<crate::procs::macos::StepTree> {
        profile_tree(&self.dir, &self.nonce)
    }

    /// Its command has ended and its container is empty, or its roots are replaced.
    pub fn remove(self) -> io::Result<()> {
        remove(&self.dir, &self.nonce, &self.lock)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tester that starts beside this one can have the new file first (hgl-ai#7288).
    #[test]
    fn a_new_record_outlasts_a_look_that_removes_its_empty_file() {
        let d = tempfile::tempdir().unwrap();
        let records = Records::new(d.path().to_owned());
        let nonce = "a".repeat(32);
        let path = file(d.path(), &nonce, "lock");
        let look = FileLock::try_lock(&path).unwrap().unwrap();
        let record = Record {
            nonce: nonce.clone(),
            what: "step".into(),
            owner: std::process::id(),
            container: Container::CapSetup,
            roots: vec![],
            boot: None,
        };
        std::thread::scope(|s| {
            let made = s.spawn(|| records.create(record).unwrap());
            remove(d.path(), &nonce, &look).unwrap();
            drop(look);
            let held = made.join().unwrap();
            assert!(held.lock.is_at(&path));
            assert!(records.dead().unwrap().is_empty());
            assert_eq!(records.live().unwrap(), 1);
        });
    }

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

    /// A reboot of the host is the way past a command that nothing else proves gone.
    #[test]
    fn a_record_from_before_the_host_started_again_is_past() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().to_path_buf());
        let past = || {
            let dead = records.dead().unwrap();
            assert_eq!(dead.len(), 1);
            dead[0].past()
        };
        let save = |boot: Option<String>| {
            let record = Record { boot, ..record(A) };
            drop(records.create(record).unwrap());
        };
        save(hgl_ai_kit::way::boot_id());
        assert!(!past());
        save(Some("an earlier start".into()));
        assert!(past());
        // One of an older tester does not say it, and one that is torn cannot.
        save(None);
        for torn in [false, true] {
            if torn {
                std::fs::write(file(dir.path(), A, "json"), b"\"nonce\" torn").unwrap();
            }
            let seen = file(dir.path(), A, "boot");
            assert!(!past() && !past());
            std::fs::write(&seen, "an earlier start").unwrap();
            assert!(past());
            std::fs::remove_file(seen).unwrap();
        }
        std::fs::write(file(dir.path(), A, "json"), [0; 9]).unwrap();
        assert!(past());
        for dead in records.dead().unwrap() {
            dead.remove().unwrap();
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// A record without data is from before a restart, unless its cap still lives.
    #[test]
    fn a_blank_record_goes_only_if_nobody_holds_its_cap() {
        use crate::cap::Method;
        use crate::exec::launch::Launcher;

        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().to_path_buf(), Method::Rlimit);
        let json = file(dir.path(), A, "json");
        let cap = file(dir.path(), A, "cap");
        for data in [vec![], vec![0u8; 9]] {
            std::fs::write(&json, &data).unwrap();
            let held = FileLock::try_lock(&cap).unwrap().unwrap();
            // Not even a note of an earlier start outweighs a cap that lives.
            std::fs::write(file(dir.path(), A, "boot"), "an earlier start").unwrap();
            for _ in 0..2 {
                let survey = launcher.take_over().unwrap();
                assert_eq!((survey.proven, survey.kept), (0, vec![A.to_owned()]));
                assert_eq!(survey.unproven, [None]);
                assert!(launcher.fenced() && json.exists() && cap.exists());
            }
            drop(held);
            assert_eq!(launcher.take_over().unwrap().proven, 1);
            assert!(!launcher.fenced());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

            // Without a cap file nothing holds it.
            std::fs::write(&json, &data).unwrap();
            assert_eq!(launcher.take_over().unwrap().proven, 1);
            assert!(!launcher.fenced());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn zeros_longer_than_a_record_are_not_blank() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().to_path_buf());
        let json = file(dir.path(), A, "json");
        for (len, past) in [(RECORD_BYTES + 1, false), (RECORD_BYTES, true)] {
            std::fs::write(&json, vec![0u8; len as usize]).unwrap();
            let dead = records.dead().unwrap();
            assert_eq!(dead.len(), 1);
            assert!(dead[0].record.is_none());
            assert_eq!(dead[0].past(), past);
        }
    }

    /// The host's start is noted whole: a write that fails leaves no note.
    #[test]
    fn the_note_of_the_hosts_start_is_renamed_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let (boot, part) = (file(dir.path(), A, "boot"), file(dir.path(), A, "part"));
        let here = || Some("this start".to_owned());
        // The part cannot be written, so nothing takes the note's place.
        std::fs::create_dir(&part).unwrap();
        assert_eq!(first_seen(dir.path(), A, here()), None);
        assert!(!boot.exists());
        std::fs::remove_dir(&part).unwrap();
        assert_eq!(first_seen(dir.path(), A, here()), here());
        assert_eq!(std::fs::read_to_string(&boot).unwrap(), "this start");
        assert!(!part.exists());
        let later = Some("a later start".to_owned());
        assert_eq!(first_seen(dir.path(), A, later), here());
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
