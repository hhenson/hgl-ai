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

use crate::limits::Live;
use tokio::sync::watch;

/// The exit status of a daemon that stopped for its replaced binary (`EX_TEMPFAIL`):
/// non-zero, so the service manager starts the new binary.
pub const EXIT_RESTART: i32 = 75;

pub use hgl_ai_kit::service::{Quiesce, until_stopped};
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

/// The file that this process was started from, also once another has its name.
#[cfg(target_os = "linux")]
pub fn own_program() -> Option<BinaryId> {
    BinaryId::of(Path::new("/proc/self/exe")).ok()
}

/// macOS has no link to that file. So it is what the path names at the first call, and
/// `main` makes that one before it does anything else.
#[cfg(not(target_os = "linux"))]
pub fn own_program() -> Option<BinaryId> {
    static OWN: std::sync::OnceLock<Option<BinaryId>> = std::sync::OnceLock::new();
    *OWN.get_or_init(|| BinaryId::of(&service_binary()?).ok())
}

/// Resolves once `path` names a file other than `start`, the same one at two looks in a
/// row, `binary_every_seconds` of `live` apart: a file still being written, or a path
/// missing for a moment during an upgrade, is not taken for the new binary. A changed
/// period counts at once, from the last look. Never resolves otherwise.
pub async fn replaced(
    path: &Path,
    start: BinaryId,
    live: &Live,
    mut look: impl FnMut(&Path) -> io::Result<BinaryId>,
) {
    let mut seen: Option<BinaryId> = None;
    let mut limits = live.changes();
    loop {
        let last = tokio::time::Instant::now();
        loop {
            let every = limits.borrow_and_update().binary_every();
            tokio::select! {
                () = tokio::time::sleep_until(last + every) => break,
                Ok(()) = limits.changed() => {}
            }
        }
        let now = look(path).ok().filter(|id| *id != start);
        if now.is_some() && now == seen {
            return;
        }
        seen = now;
    }
}

/// Turns true once this process's binary has been replaced; stays false when its path
/// cannot be read at start. It looks each `binary_every_seconds` of `live`. Call inside a
/// Tokio runtime.
pub fn watch_binary(live: Live) -> watch::Receiver<bool> {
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
        replaced(&path, start, &live, BinaryId::of).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::Duration;

    const EVERY: Duration = Duration::from_secs(30);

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
        let path = Path::new("service");
        let live = Live::default();
        tokio::select! {
            () = replaced(path, id(1), &live, look) => Some(*taken.borrow()),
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
        let path = Path::new("x");
        replaced(path, id(1), &Live::default(), |_| Ok(id(2))).await;
        assert_eq!(start.elapsed(), EVERY * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_period_holds_from_the_next_look() {
        let live = Live::default();
        let start = tokio::time::Instant::now();
        let look = |_: &Path| {
            live.set(crate::limits::Limits {
                binary_every_seconds: 7,
                ..Default::default()
            });
            Ok(id(2))
        };
        replaced(Path::new("x"), id(1), &live, look).await;
        assert_eq!(start.elapsed(), Duration::from_secs(30 + 7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_period_that_changes_between_two_looks_counts_from_the_last_one() {
        // Within the new period, and after it: then the look is due at once.
        for (edit, end) in [(10, 30 + 30), (100, 100 + 30)] {
            let live = Live::default();
            live.set(crate::limits::Limits {
                binary_every_seconds: 1800,
                ..Default::default()
            });
            let start = tokio::time::Instant::now();
            tokio::join!(
                replaced(Path::new("x"), id(1), &live, |_| Ok(id(2))),
                async {
                    tokio::time::advance(Duration::from_secs(edit)).await;
                    live.set(Default::default());
                }
            );
            assert_eq!(start.elapsed(), Duration::from_secs(end));
        }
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
        let stop = tokio::sync::Notify::new();
        let stopping = tokio::sync::Notify::new();
        let work = async {
            for n in 0..10 {
                let _unit = gate.unit().await;
                if n == 1 {
                    stop.notify_one();
                    stopping.notified().await;
                }
                done.borrow_mut().push(n);
            }
        };
        let shutdown = async {
            stop.notified().await;
            // until_stopped queues its writer in this same poll. Work can
            // finish the second unit only once shutdown has observed it.
            stopping.notify_one();
        };
        assert_eq!(until_stopped(&gate, work, shutdown).await, None);
        assert_eq!(*done.borrow(), vec![0, 1]);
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
        waiting.await.unwrap();
        let (tx, mut rx) = watch::channel(false);
        drop(tx);
        assert!(
            futures::poll!(Box::pin(fired(&mut rx))).is_pending(),
            "a dropped sender read as a replacement"
        );
    }
}
