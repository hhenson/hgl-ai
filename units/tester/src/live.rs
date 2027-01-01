//! The runs a lane's builder processes execute now, on this host's disk (hgl-ai#1122).
//!
//! During a handover an outgoing builder finishes its runs while the incoming one takes
//! new jobs; both use the same job, log and cache roots. `<logs>.live/<run id>` is held
//! with `flock` by the process executing that run and names its process and the job
//! directories it uses. A process knows its own runs; every other held file is another
//! process's, and a file nobody holds is left by a process that is gone. The lock goes with
//! the process, so a crash leaves nothing that looks live.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::lock::FileLock;

/// Serializes adding a job directory with the startup cleanup of job directories.
const GATE: &str = ".gate";
/// Marks a run file of a process that releases the run before it acknowledges the job
/// (hgl-ai#1530), followed by the stream sequence of the job's delivery: while the file is
/// held, that delivery is still handed out on the hub, unless the stream no longer keeps
/// it (r23, Forge 7789). An older builder acknowledges first; its files lack the line and
/// prove nothing, as does the line without a sequence. Older readers take the line for a
/// job directory name, which no cleanup finds.
pub const RELEASED_FIRST: &str = "# released before ack";
/// Before what a tester needs to have in common with the one that has the run
/// (`Lane::beside`). Older readers skip the line.
const BESIDE: &str = "# beside ";
/// Nothing of the run executes any more. Only its result may still have to be sent.
const ENDED: &str = "# ended";

pub struct Live {
    dir: PathBuf,
    /// This process's runs and the job directories each uses.
    own: Mutex<BTreeMap<String, Vec<String>>>,
    beside: String,
}

/// One run of this process, registered until dropped.
pub struct Run {
    live: Arc<Live>,
    id: String,
    lock: FileLock,
    dirs: Vec<String>,
    /// The stream sequence of the job's delivery.
    seq: u64,
}

/// What other processes of the lane are running now.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Others {
    /// Run id to the PID executing it.
    pub runs: BTreeMap<String, u32>,
    /// The job directories they use (names under `jobs/`).
    pub dirs: BTreeSet<String>,
    /// The delivery stream sequences of the `runs` of processes that release a run before
    /// they acknowledge its job ([`RELEASED_FIRST`]): only those prove the job is still
    /// handed out, while the stream keeps it.
    pub released_first: Vec<u64>,
    /// Run id to what the process that has it states after [`BESIDE`].
    pub beside: BTreeMap<String, String>,
    /// Delivery guards for subscribers count toward inbox credit, never slots.
    subscribers: BTreeSet<String>,
}

impl Others {
    /// The outgoing process, where one runs anything: its PID and its runs.
    pub fn outgoing(&self) -> Option<(u32, u32)> {
        let pid = self
            .runs
            .iter()
            .filter(|(id, _)| !self.subscribers.contains(*id))
            .map(|(_, pid)| *pid)
            .max()?;
        Some((pid, (self.runs.len() - self.subscribers.len()) as u32))
    }

    /// Runs of a process that acknowledges a job before it releases the run (an older
    /// builder, or a file not yet written): whether their jobs are still handed out is
    /// unknown until they end (hgl-ai#1530 r23).
    pub fn legacy(&self) -> usize {
        self.runs.len().saturating_sub(self.released_first.len())
    }
}

impl Live {
    /// The registry of the lane whose logs are in `logs`.
    pub fn new(logs: &Path) -> Arc<Live> {
        Self::stating(logs, String::new())
    }

    /// The same. Each run of this process states `beside` in its file.
    pub fn stating(logs: &Path, beside: String) -> Arc<Live> {
        Arc::new(Live {
            dir: logs.with_extension("live"),
            own: Mutex::default(),
            beside,
        })
    }

    fn content(&self, dirs: &[String], seq: u64) -> Vec<u8> {
        let mut s = format!("pid {}\n{RELEASED_FIRST} {seq}\n", std::process::id());
        if !self.beside.is_empty() {
            s.push_str(&format!("{BESIDE}{}\n", self.beside));
        }
        for d in dirs {
            s.push_str(d);
            s.push('\n');
        }
        s.into_bytes()
    }

    /// The registry's directory, `<logs>.live`, where the step pools keep their ledger too.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Hold run `id` for this process, the job delivered at stream sequence `seq`.
    pub fn register(self: &Arc<Self>, id: &str, seq: u64) -> io::Result<Run> {
        self.register_job(id, seq, false)
    }

    pub(crate) fn register_job(
        self: &Arc<Self>,
        id: &str,
        seq: u64,
        subscriber: bool,
    ) -> io::Result<Run> {
        crate::build::check_build_id(id)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let path = self.dir.join(id);
        let lock = loop {
            match FileLock::try_lock(&path)? {
                // A stale file removed between our open and our lock: open the new one.
                Some(l) if !l.is_at(&path) => continue,
                Some(l) => break l,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("run {id} is held by another builder process"),
                    ));
                }
            }
        };
        let mut content = self.content(&[], seq);
        if subscriber {
            content.extend_from_slice(b"# subscriber\n");
        }
        lock.rewrite(&content)?;
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), Vec::new());
        Ok(Run {
            live: self.clone(),
            id: id.to_string(),
            lock,
            dirs: Vec::new(),
            seq,
        })
    }

    /// What each run of this process states of it.
    pub fn stated(&self) -> &str {
        &self.beside
    }

    /// Exclude [`Self::add_dir`] while the caller cleans job directories.
    pub fn gate(&self) -> io::Result<FileLock> {
        FileLock::lock(&self.dir.join(GATE))
    }

    /// Record that `run` uses job directory `name`, before it is created.
    pub fn add_dir(&self, run: &mut Run, name: &str) -> io::Result<()> {
        if run.dirs.iter().any(|d| d == name) {
            return Ok(());
        }
        let _gate = self.gate()?;
        run.dirs.push(name.to_string());
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(run.id.clone(), run.dirs.clone());
        run.lock.rewrite(&self.content(&run.dirs, run.seq))
    }

    /// The job directories every process of the lane uses now, this one's included: what
    /// a cleanup beside this process's own builds keeps (hgl-ai#1250). Call it under
    /// [`Self::gate`], which orders it with [`Self::add_dir`].
    pub fn in_use(&self) -> io::Result<BTreeSet<String>> {
        let mut dirs = self.others()?.dirs;
        let own = self.own.lock().unwrap_or_else(|e| e.into_inner());
        dirs.extend(own.values().flatten().cloned());
        Ok(dirs)
    }

    /// The runs other processes hold. Files no process holds are removed.
    pub fn others(&self) -> io::Result<Others> {
        let mut out = Others::default();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        let own: BTreeSet<String> = self
            .own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for entry in entries {
            let entry = entry?;
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if crate::build::check_build_id(&id).is_err() || own.contains(&id) {
                continue;
            }
            let path = entry.path();
            match FileLock::try_lock(&path)? {
                Some(stale) => {
                    if stale.is_at(&path) {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                None => {
                    // A held run whose file cannot be read is an error, never a run that
                    // proves nothing (hgl-ai#1530 r23): admission waits on it. A file gone
                    // meanwhile is a run that ended.
                    let text = match std::fs::read_to_string(&path) {
                        Ok(t) => t,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => {
                            return Err(io::Error::new(e.kind(), format!("reading run {id}: {e}")));
                        }
                    };
                    let mut lines = text.lines();
                    let pid = lines
                        .next()
                        .and_then(|l| l.strip_prefix("pid "))
                        .and_then(|p| p.trim().parse().ok())
                        .unwrap_or(0);
                    // Other `#` lines (an older builder's step admission marker) name no
                    // directory.
                    for line in lines.filter(|l| !l.is_empty()) {
                        if let Some(seq) = line.strip_prefix(RELEASED_FIRST) {
                            // Without a sequence it proves nothing: a legacy run.
                            if let Ok(seq) = seq.trim().parse() {
                                out.released_first.push(seq);
                            }
                        } else if let Some(beside) = line.strip_prefix(BESIDE) {
                            out.beside.insert(id.clone(), beside.to_owned());
                        } else if line == "# subscriber" {
                            out.subscribers.insert(id.clone());
                        } else if !line.starts_with('#') {
                            out.dirs.insert(line.to_owned());
                        }
                    }
                    out.runs.insert(id, pid);
                }
            }
        }
        Ok(out)
    }

    /// Whether the process that has the run `id` states that nothing of it executes.
    pub fn has_ended(&self, id: &str) -> bool {
        std::fs::read_to_string(self.dir.join(id))
            .is_ok_and(|text| text.lines().any(|line| line == ENDED))
    }

    /// Hold off a registration while checking or updating the hub record of this run.
    pub fn try_idle(&self, id: &str) -> io::Result<Option<FileLock>> {
        try_run_lock(&self.dir, id)
    }
}

pub(crate) fn try_run_lock(dir: &Path, id: &str) -> io::Result<Option<FileLock>> {
    crate::build::check_build_id(id)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let path = dir.join(id);
    // A successor can replace a stale file between open and lock. Leave that
    // invocation for the next check if the lock protects a different inode.
    Ok(FileLock::try_lock(&path)?.filter(|lock| lock.is_at(&path)))
}

impl Run {
    /// State that nothing of this run executes any more.
    pub fn note_ended(&self) -> io::Result<()> {
        self.lock.append(format!("{ENDED}\n").as_bytes())
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        // Removed while still held: a reader that opened it first finds it gone or held.
        if self.lock.is_at(&self.live.dir.join(&self.id)) {
            let _ = std::fs::remove_file(self.live.dir.join(&self.id));
        }
        self.live
            .own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "20261205-100000-aaaaaa";
    const B: &str = "20261205-100001-bbbbbb";

    #[test]
    fn subscribers_keep_inbox_credit_without_occupying_an_outgoing_slot() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("lane");
        let (outgoing, incoming) = (Live::new(&logs), Live::new(&logs));
        let leader = outgoing.register(A, 1).unwrap();
        let _sub = outgoing.register_job(B, 2, true).unwrap();
        let seen = incoming.others().unwrap();
        assert_eq!(seen.outgoing(), Some((std::process::id(), 1)));
        assert_eq!(seen.legacy(), 0);
        assert_eq!(seen.released_first.len(), 2);
        drop(leader);
        assert_eq!(incoming.others().unwrap().outgoing(), None);
    }

    /// Two registries on one directory stand for two processes: each sees the other's
    /// runs and directories, never its own, and a released run is gone for both.
    #[test]
    fn each_process_sees_only_the_others_runs() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("lab1");
        let (outgoing, incoming) = (Live::new(&logs), Live::new(&logs));
        let mut a = outgoing.register(A, 1).unwrap();
        outgoing.add_dir(&mut a, "cache-lab1.linux-x").unwrap();
        outgoing.add_dir(&mut a, &format!("{A}-r1")).unwrap();
        let b = incoming.register(B, 1).unwrap();
        let seen = incoming.others().unwrap();
        assert_eq!(
            seen.runs,
            BTreeMap::from([(A.to_string(), std::process::id())])
        );
        assert_eq!(
            seen.dirs,
            BTreeSet::from(["cache-lab1.linux-x".to_string(), format!("{A}-r1")])
        );
        assert_eq!(seen.outgoing(), Some((std::process::id(), 1)));
        assert_eq!(
            outgoing.others().unwrap().runs.keys().collect::<Vec<_>>(),
            [B]
        );
        assert!(incoming.register(A, 1).is_err(), "one process per run");
        drop(a);
        assert_eq!(incoming.others().unwrap(), Others::default());
        assert_eq!(incoming.others().unwrap().outgoing(), None);
        drop(b);
        assert!(
            std::fs::read_dir(logs.with_extension("live"))
                .unwrap()
                .flatten()
                .all(|e| e.file_name() == GATE)
        );
    }

    /// hgl-ai#1250: a cleanup retried beside this process's builds keeps their job
    /// directories as well as the other process's; a released run's are no longer kept.
    #[test]
    fn in_use_holds_this_process_s_directories_too() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("lab1");
        let (outgoing, incoming) = (Live::new(&logs), Live::new(&logs));
        let mut a = outgoing.register(A, 1).unwrap();
        outgoing.add_dir(&mut a, A).unwrap();
        let mut b = incoming.register(B, 1).unwrap();
        incoming.add_dir(&mut b, B).unwrap();
        incoming.add_dir(&mut b, &format!("{B}-r1")).unwrap();
        let both = BTreeSet::from([A.to_string(), B.to_string(), format!("{B}-r1")]);
        assert_eq!(incoming.in_use().unwrap(), both);
        assert_eq!(outgoing.in_use().unwrap(), both);
        drop(b);
        assert_eq!(incoming.in_use().unwrap(), BTreeSet::from([A.to_string()]));
        drop(a);
        assert!(incoming.in_use().unwrap().is_empty());
    }

    /// hgl-ai#1530 r23 (Forge 7770): a held run file that cannot be read is an error, not a
    /// run with nothing in it.
    #[test]
    fn a_held_run_that_cannot_be_read_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("lab1");
        let lock = FileLock::try_lock(&logs.with_extension("live").join(A))
            .unwrap()
            .unwrap();
        lock.rewrite(b"pid 1\n\xff\n").unwrap();
        let e = Live::new(&logs).others().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(e.to_string().contains(A), "{e}");
    }

    /// A file left by a process that is gone (no lock on it) is not a live run.
    #[test]
    fn a_file_nobody_holds_is_removed() {
        let d = tempfile::tempdir().unwrap();
        let logs = d.path().join("lab1");
        let dir = logs.with_extension("live");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(A), "pid 1\njob\n").unwrap();
        let live = Live::new(&logs);
        assert_eq!(live.others().unwrap(), Others::default());
        assert!(!dir.join(A).exists());
        live.register(A, 1).unwrap();
    }
}
