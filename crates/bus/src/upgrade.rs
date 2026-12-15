//! A daemon notices that its binary was replaced (hgl-ai#1136, part 1 of hgl-ai#810).
//!
//! Each service (bridge, coordinator, console, Slack adapter, builder) watches the path
//! its service manager starts: `argv[0]`, followed through symlinks, so a Homebrew
//! upgrade that moves `opt/hgl-ai` to a new keg counts as well as a file replaced in
//! place. On a replacement the daemon finishes or hands off its running work and exits
//! with [`EXIT_RESTART`]. Both service managers restart a job on a non-zero exit
//! (systemd `Restart=on-failure`, launchd `KeepAlive` `SuccessfulExit=false`), so the
//! new binary starts the same way under each; no code path differs between them.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;

/// The exit status of a daemon that stopped for its replaced binary (`EX_TEMPFAIL`):
/// non-zero, so the service manager starts the new binary.
pub const EXIT_RESTART: i32 = 75;

/// How often the binary is looked at.
pub const EVERY: Duration = Duration::from_secs(30);

/// Deploy builds supply the full commit. Cargo tracks this input without consulting Git.
pub const BUILD_COMMIT: Option<&str> = {
    let commit = option_env!("HGL_AI_BUILD_COMMIT");
    if let Some(sha) = commit {
        assert!(
            hgl_ai_proto::turns::is_head(sha),
            "HGL_AI_BUILD_COMMIT must be 40 hex digits"
        );
    }
    commit
};

/// Captured on entry to the binary, shared by all its lanes and heartbeats.
pub fn started_at() -> &'static str {
    static START: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    START.get_or_init(hgl_ai_proto::utc_now_stamp)
}

/// What tells one file from another at a path: a new version is a new inode (an atomic
/// rename or a switched symlink), or new contents (size or modification time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryId {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
}

impl BinaryId {
    /// The file `path` names now, through symlinks.
    pub fn of(path: &Path) -> io::Result<BinaryId> {
        let m = std::fs::metadata(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(BinaryId {
                dev: m.dev(),
                ino: m.ino(),
                len: m.len(),
                mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            })
        }
        #[cfg(not(unix))]
        {
            let mtime_ns = m
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i128);
            Ok(BinaryId {
                dev: 0,
                ino: 0,
                len: m.len(),
                mtime_ns,
            })
        }
    }
}

/// The path this process was started from: `argv[0]` when absolute (as every service
/// unit starts it), else the resolved executable.
pub fn service_binary() -> Option<PathBuf> {
    std::env::args_os()
        .next()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::current_exe().ok())
}

/// Resolves once `path` names a file other than `start`, the same one at two looks in a
/// row, `every` apart: a file still being written, or a path missing for a moment during
/// an upgrade, is not taken for the new binary. Never resolves otherwise.
pub async fn replaced(
    path: &Path,
    start: BinaryId,
    every: Duration,
    mut look: impl FnMut(&Path) -> io::Result<BinaryId>,
) {
    let mut seen: Option<BinaryId> = None;
    loop {
        tokio::time::sleep(every).await;
        let now = look(path).ok().filter(|id| *id != start);
        if now.is_some() && now == seen {
            return;
        }
        seen = now;
    }
}

/// Turns true once this process's binary has been replaced; stays false when its path
/// cannot be read at start. Call inside a Tokio runtime.
pub fn watch_binary() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    let Some(path) = service_binary() else {
        tracing::warn!("no binary path to watch; this daemon will not restart on an upgrade");
        return rx;
    };
    let start = match BinaryId::of(&path) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(path = %path.display(), "cannot watch the binary ({e}); this daemon will not restart on an upgrade");
            return rx;
        }
    };
    tokio::spawn(async move {
        replaced(&path, start, EVERY, BinaryId::of).await;
        tracing::info!(path = %path.display(), "the binary was replaced; finishing running work, then restarting");
        tx.send_replace(true);
        // Keep the sender: a dropped one would read as "never" to `fired`.
        std::future::pending::<()>().await;
    });
    rx
}

/// Waits until `rx` reads true; never returns once its sender is gone without that.
pub async fn fired(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// The units of work a daemon finishes before it stops: a delivery and its
/// acknowledgement, a coordinator round. Each holds [`Quiesce::unit`] while it runs and
/// lets it go before it waits for the next; [`until_stopped`] waits for the running ones
/// and keeps new ones from starting.
#[derive(Debug, Default)]
pub struct Quiesce(tokio::sync::RwLock<()>);

impl Quiesce {
    /// Held while one unit of work runs; waits while the daemon is stopping.
    pub async fn unit(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.0.read().await
    }
}

/// This process's units of work (one daemon per process).
pub fn work() -> &'static Quiesce {
    static WORK: std::sync::OnceLock<Quiesce> = std::sync::OnceLock::new();
    WORK.get_or_init(Quiesce::default)
}

/// Run `work` until `stop`; then until no unit of `gate` runs, and drop `work` there,
/// between its units. `None`: stopped; `Some`: `work` ended on its own first.
pub async fn until_stopped<T>(
    gate: &Quiesce,
    work: impl Future<Output = T>,
    stop: impl Future<Output = ()>,
) -> Option<T> {
    let idle = async {
        stop.await;
        tracing::info!("stopping once the running work is done");
        // Fair: once queued, no new unit starts before the running ones end.
        gate.0.write().await
    };
    tokio::select! {
        out = work => Some(out),
        _idle = idle => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    fn id(ino: u64) -> BinaryId {
        BinaryId {
            dev: 1,
            ino,
            len: 10,
            mtime_ns: 0,
        }
    }

    /// `replaced` against a scripted sequence of looks (`None`: the path cannot be
    /// read); the number of looks it took, or `None` if it had not resolved by the look
    /// after the script.
    async fn looks(script: &[Option<BinaryId>]) -> Option<usize> {
        let left = RefCell::new(script.iter().copied().collect::<VecDeque<_>>());
        let taken = RefCell::new(0usize);
        let ran_out = tokio::sync::Notify::new();
        let look = |_: &Path| {
            *taken.borrow_mut() += 1;
            match left.borrow_mut().pop_front() {
                Some(Some(id)) => Ok(id),
                Some(None) => Err(io::Error::from(io::ErrorKind::NotFound)),
                None => {
                    ran_out.notify_one();
                    Ok(id(1))
                }
            }
        };
        let path = Path::new("/opt/hgl-ai/bin/hgl-ai");
        tokio::select! {
            () = replaced(path, id(1), EVERY, look) => Some(*taken.borrow()),
            () = ran_out.notified() => None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_binary_counts_once_seen_twice_in_a_row() {
        assert_eq!(
            looks(&[Some(id(1)), Some(id(2)), Some(id(2))]).await,
            Some(3)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_binary_or_a_passing_gap_is_no_replacement() {
        // Unchanged, then the path missing during an upgrade, then a half-written file
        // that the next look no longer shows, then the original back.
        assert_eq!(
            looks(&[Some(id(1)), None, None, Some(id(3)), Some(id(1)), None]).await,
            None
        );
        // A gap between two sightings of the new file restarts the count.
        assert_eq!(
            looks(&[Some(id(2)), None, Some(id(2)), Some(id(2))]).await,
            Some(4)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn new_contents_at_the_same_inode_count() {
        let rewritten = BinaryId { len: 11, ..id(1) };
        assert_eq!(looks(&[Some(rewritten), Some(rewritten)]).await, Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_is_taken_two_looks_after_it_lands() {
        let start = tokio::time::Instant::now();
        let path = Path::new("/x");
        replaced(path, id(1), EVERY, |_| Ok(id(2))).await;
        assert_eq!(start.elapsed(), EVERY * 2);
    }

    #[test]
    fn a_renamed_replacement_and_a_switched_symlink_are_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let keg = |v: &str| {
            let p = dir.path().join(v);
            std::fs::write(&p, v).unwrap();
            p
        };
        let (old, new) = (keg("1.0"), keg("2.0"));
        let link = dir.path().join("hgl-ai");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&old, &link).unwrap();
            let before = BinaryId::of(&link).unwrap();
            assert_eq!(before, BinaryId::of(&link).unwrap());
            let tmp = dir.path().join("hgl-ai.new");
            std::os::unix::fs::symlink(&new, &tmp).unwrap();
            std::fs::rename(&tmp, &link).unwrap();
            assert_ne!(before, BinaryId::of(&link).unwrap());
        }
        let before = BinaryId::of(&old).unwrap();
        std::fs::copy(&new, dir.path().join("staged")).unwrap();
        std::fs::rename(dir.path().join("staged"), &old).unwrap();
        assert_ne!(before, BinaryId::of(&old).unwrap());
    }

    /// A stop waits for the unit in progress, which completes; a unit due after the stop
    /// never starts, and the loop is dropped between units.
    #[tokio::test(start_paused = true)]
    async fn a_stop_lets_the_running_unit_finish_and_starts_no_other() {
        let gate = Quiesce::default();
        let done = RefCell::new(Vec::new());
        let unit = Duration::from_secs(10);
        let work = async {
            for n in 0..10 {
                {
                    let _unit = gate.unit().await;
                    tokio::time::sleep(unit).await;
                    done.borrow_mut().push(n);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        // The stop comes halfway through the second unit (at 11s + 5s).
        let stop = tokio::time::sleep(Duration::from_secs(16));
        let start = tokio::time::Instant::now();
        assert_eq!(until_stopped(&gate, work, stop).await, None);
        assert_eq!(*done.borrow(), vec![0, 1]);
        assert_eq!(start.elapsed(), Duration::from_secs(21));
        // Work that ends on its own is returned.
        assert_eq!(
            until_stopped(&gate, async { 7 }, std::future::pending()).await,
            Some(7)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fired_waits_for_true_and_never_for_a_dropped_sender() {
        let (tx, mut rx) = watch::channel(false);
        let waiting = tokio::spawn(async move { fired(&mut rx).await });
        tx.send_replace(true);
        tokio::time::timeout(EVERY, waiting).await.unwrap().unwrap();
        let (tx, mut rx) = watch::channel(false);
        drop(tx);
        assert!(
            tokio::time::timeout(EVERY, fired(&mut rx)).await.is_err(),
            "a dropped sender read as a replacement"
        );
    }
}
