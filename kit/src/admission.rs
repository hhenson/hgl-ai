//! Gate priority and queue markers shared by tester and builder.
//! Use queue markers under the pool lock. Each unit checks liveness and counts reservations.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// The running gate count per repository on one host.
pub struct GateLoad<'a>(BTreeMap<&'a str, usize>);

impl<'a> GateLoad<'a> {
    pub fn new(running_repos: impl IntoIterator<Item = &'a str>) -> Self {
        let mut counts = BTreeMap::new();
        for repo in running_repos {
            *counts.entry(repo).or_default() += 1;
        }
        Self(counts)
    }

    /// Lower keys go first. Pass the repository for a gate and `None` for an
    /// ordinary request. Use arrival order to break ties.
    pub fn priority(&self, gate_repo: Option<&str>) -> (bool, usize) {
        match gate_repo {
            Some(repo) => (false, self.0.get(repo).copied().unwrap_or_default()),
            None => (true, 0),
        }
    }
}

pub const LEDGER_PREFIX: &str = ".pool.";

/// A fresh name per pool, even after a process restarts with the same PID.
pub fn ledger_path(dir: &Path) -> PathBuf {
    let nonce = uuid::Uuid::new_v4().simple();
    dir.join(format!("{LEDGER_PREFIX}{}.{nonce}", std::process::id()))
}

#[cfg(unix)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    let (volume, index) = crate::windows::identity(file)?;
    Ok((volume.into(), index))
}

/// A process start token stays fixed across ledger rewrites but changes on PID reuse.
pub type StartToken = Box<dyn Fn(u32) -> io::Result<u64> + Send + Sync>;

struct Peer {
    identity: (u64, u64),
    // Prevent inode recycling on Unix. On Windows a retained handle can
    // delay deletion and prevent the legacy writer reopening the name.
    #[cfg(unix)]
    _pin: File,
    legacy: Option<(u32, u64)>,
}

pub struct Predecessors {
    peers: BTreeMap<PathBuf, Peer>,
    start: StartToken,
}

// Legacy suffixes are decimal counters. New writers use a fresh 32-digit hex nonce.
fn legacy_pid(path: &Path) -> Option<u32> {
    let (pid, suffix) = path
        .file_name()?
        .to_str()?
        .strip_prefix(LEDGER_PREFIX)?
        .split_once('.')?;
    if suffix.len() == 32 {
        return None;
    }
    suffix.parse::<u64>().ok()?;
    pid.parse().ok()
}

fn token(start: &StartToken, pid: u32) -> io::Result<Option<u64>> {
    match start(pid) {
        // The owner can exit without the gate.
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) || e.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        result => result.map(Some),
    }
}

impl Predecessors {
    /// Snapshot live peers before registering this pool under the same lock.
    pub fn snapshot(
        dir: &Path,
        live: impl Fn(&Path) -> io::Result<bool>,
        start: StartToken,
    ) -> io::Result<Self> {
        let mut peers = BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(LEDGER_PREFIX)
            {
                continue;
            }
            let path = entry.path();
            if !live(&path)? {
                continue;
            }
            // Before cleanup a legacy writer can relock the very same file
            // after a crash. Check the process lifetime as well as the file.
            let file = match File::open(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            let legacy = if let Some(pid) = legacy_pid(&path) {
                let Some(id) = token(&start, pid)? else {
                    continue;
                };
                // The owner can die during the sample, leaving a reused PID's
                // token. Its replacement cannot relock until we release the gate.
                if !live(&path)? {
                    continue;
                }
                Some((pid, id))
            } else {
                None
            };
            peers.insert(
                path,
                Peer {
                    identity: identity(&file)?,
                    #[cfg(unix)]
                    _pin: file,
                    legacy,
                },
            );
        }
        Ok(Self { peers, start })
    }

    /// Only an earlier live queue holds up ordinary work. Legacy pools publish .wait.
    pub fn queued(&self, path: &Path) -> io::Result<bool> {
        let Some(peer) = self.peers.get(path) else {
            return Ok(false);
        };
        if !waiter(path).try_exists()? && !sidecar(path, "wait").try_exists()? {
            return Ok(false);
        }
        let current = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        Ok(peer.identity == identity(&current)?
            && match peer.legacy {
                Some((pid, id)) => token(&self.start, pid)? == Some(id),
                None => true,
            })
    }
}

pub fn sidecar(path: &Path, prefix: &str) -> PathBuf {
    path.with_file_name(format!(
        ".{prefix}{}",
        path.file_name().unwrap().to_string_lossy()
    ))
}

// A legacy reader must never wait for a successor's queue.
pub fn waiter(path: &Path) -> PathBuf {
    sidecar(path, "queued")
}

pub fn publish(path: &Path, queued: bool) -> io::Result<()> {
    if queued {
        File::create(waiter(path))?;
        return Ok(());
    }
    match fs::remove_file(waiter(path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
