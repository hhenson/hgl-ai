//! The records of the commands a lane starts (docs/build.md §2b, BUILD-19): one file for
//! each command that can change the executor, `<records>/<nonce>.json`, written before
//! the command starts and removed once it has ended and its container is empty.
//!
//! The process that started the command holds the file with `flock` until then, so a
//! record nobody holds is a former holder's: its owner is gone and its command may live
//! on. A record appears whole: it is written beside its final name, locked, and renamed
//! into place.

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
    /// The session the command leads; `None` until it started. `leader` is the
    /// leader's start token ([`hgl_ai_cap::procs::Process::start_token`]): while that
    /// process lives, its session is the command's.
    Session {
        sid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leader: Option<u64>,
    },
}

/// One recorded command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Also in the command's environment ([`hgl_ai_cap::container::NONCE_ENV`]).
    pub nonce: String,
    /// What it is (`git`, `step`, `fetch`, ...), for the log.
    pub what: String,
    /// The process that started it.
    pub owner: u32,
    pub container: Container,
    /// Everything the command may write.
    pub roots: Vec<String>,
}

/// The records of one lane.
#[derive(Debug, Clone)]
pub struct Records {
    dir: PathBuf,
}

/// A record of this process's: removed with [`Held::remove`], else left for a successor
/// when dropped.
pub struct Held {
    lock: FileLock,
    path: PathBuf,
    record: Record,
}

/// A record whose owner is gone, held by this process now.
pub struct Dead {
    lock: FileLock,
    path: PathBuf,
    /// `None` when it could not be read (its owner stopped while writing it): its
    /// command and roots are unknown.
    pub record: Option<Record>,
}

/// Bound on a record's size.
const RECORD_BYTES: u64 = 64 << 10;

impl Records {
    pub fn new(dir: PathBuf) -> Records {
        Records { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Write `record` and hold it.
    pub fn create(&self, record: Record) -> io::Result<Held> {
        if !hgl_ai_cap::container::valid_nonce(&record.nonce) {
            return Err(io::Error::other(
                "a record's nonce is 32 hexadecimal digits",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{}.json", record.nonce));
        let part = self.dir.join(format!("{}.part", record.nonce));
        let lock = FileLock::try_lock(&part)?
            .ok_or_else(|| io::Error::other("a new record is held by another process"))?;
        lock.rewrite(&serde_json::to_vec(&record)?)?;
        // The lock is the file's, and goes with it to its name.
        if let Err(e) = std::fs::rename(&part, &path) {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        Ok(Held { lock, path, record })
    }

    /// The records whose owner is gone, each held now; a part file a gone owner left
    /// before its command could start is removed.
    pub fn dead(&self) -> io::Result<Vec<Dead>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut dead = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("json" | "part")) {
                continue;
            }
            let Some(lock) = FileLock::try_lock_existing(&path)? else {
                continue;
            };
            if !lock.is_at(&path) {
                // Removed (or renamed into place) since it was listed.
                continue;
            }
            if ext == Some("part") {
                std::fs::remove_file(&path)?;
                continue;
            }
            let record = read(&path)
                .ok()
                .filter(|r: &Record| hgl_ai_cap::container::valid_nonce(&r.nonce));
            dead.push(Dead { lock, path, record });
        }
        dead.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(dead)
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
            if path.extension().is_some_and(|e| e == "json")
                && path.exists()
                && FileLock::try_lock_existing(&path)?.is_none()
            {
                n += 1;
            }
        }
        Ok(n)
    }
}

fn read(path: &Path) -> io::Result<Record> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(RECORD_BYTES)
        .read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

impl Held {
    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Name the container once it is known (a session's id).
    pub fn set_container(&mut self, container: Container) -> io::Result<()> {
        self.record.container = container;
        self.lock.rewrite(&serde_json::to_vec(&self.record)?)
    }

    /// The command has ended and its container is empty.
    pub fn remove(self) -> io::Result<()> {
        // Removed while held: a successor never takes a record that is being removed.
        std::fs::remove_file(&self.path)?;
        drop(self.lock);
        Ok(())
    }
}

impl Dead {
    /// Its command has ended and its container is empty, or its roots are replaced.
    pub fn remove(self) -> io::Result<()> {
        std::fs::remove_file(&self.path)?;
        drop(self.lock);
        Ok(())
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
