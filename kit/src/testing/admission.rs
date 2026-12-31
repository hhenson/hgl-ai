//! Admission scenarios shared by builder and tester.

/// A running eight-job step leaves four GiB. Lower a queued request to
/// four jobs and try to pass it with a one-job step before its next turn.
pub fn resize<C, P>(
    client: impl Fn() -> C,
    admit: impl Fn(&C, &str) -> Option<P>,
    change: impl FnOnce(),
    jobs: impl Fn(&P) -> usize,
) {
    let (running, waiting, later) = (client(), client(), client());
    let work = "memory_per_job_mib=1024";
    let held = admit(&running, work).unwrap();
    assert!(admit(&waiting, work).is_none());
    change();
    assert!(admit(&later, "jobs=1\nmemory_per_job_mib=1024").is_none());
    let next = admit(&waiting, work).unwrap();
    assert_eq!((jobs(&held), jobs(&next)), (8, 4));
}

/// Release the peer at the first snapshot. Only the waiter outside the
/// backfill's group could have run alongside it.
pub fn backfill<P>(
    held: P,
    run: impl FnOnce(&[(&str, u64, Option<&str>)], &mut dyn FnMut(Vec<String>)),
) {
    let mut held = Some(held);
    let steps = [
        ("same", 8, Some("lint")),
        ("large", 8, None),
        ("small", 1, Some("lint")),
    ];
    let mut seen = Vec::new();
    run(&steps, &mut |waits| {
        seen.push(waits);
        drop(held.take());
    });
    assert_eq!(seen[0], ["large"], "{seen:?}");
}

/// Run the same legacy writer against each unit's locks and admission clients.
pub fn legacy<L: Send + 'static, C, P, T: Fn(u64)>(
    dir: &std::path::Path,
    lock: impl Fn(&std::path::Path) -> std::io::Result<Option<L>>,
    open: impl Fn(crate::admission::StartToken) -> (C, C, std::path::PathBuf, T),
    take: impl Fn(&C, u64, bool) -> Option<P>,
) {
    use std::fs;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };
    let files = |pid: u32| {
        let path = dir.join(format!(".pool.{pid}.0"));
        let marker = crate::admission::sidecar(&path, "wait");
        (path, marker)
    };
    let hold_at = |path: &std::path::Path, bytes: u64| {
        let guard = lock(path).unwrap().unwrap();
        fs::write(path, format!("{bytes}\n")).unwrap();
        guard
    };
    let owner = Arc::new(AtomicU64::new(1));
    let join = |crash: Option<L>| {
        let owner = owner.clone();
        let crash = Mutex::new(crash);
        open(Box::new(move |pid| {
            // The units' process handles refuse PID 1, so that nothing can signal it.
            if pid == 1 {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            assert_eq!(pid, 42);
            if crash.lock().unwrap().take().is_some() {
                owner.fetch_add(1, Ordering::SeqCst);
            }
            Ok(owner.load(Ordering::SeqCst))
        }))
    };

    // A torn marker still blocks ordinary steps. A gate counts the full charge.
    // The first process of a container has PID 1.
    for pid in [42, 1] {
        let (path, marker) = files(pid);
        let old = hold_at(&path, 60);
        let (next, gate, ledger, _) = join(None);
        fs::write(&marker, b"\n").unwrap();
        assert!(take(&next, 10, true).is_none());
        assert!(take(&gate, 41, false).is_none());
        assert!(take(&gate, 40, false).is_some());
        assert!(!crate::admission::sidecar(&ledger, "wait").exists());
        fs::remove_file(&marker).unwrap();
        assert!(take(&next, 41, false).is_none());
        assert!(take(&next, 10, true).is_some());
        fs::write(&marker, b"[[0,0],[120,0]]").unwrap();
        assert!(take(&next, 10, true).is_none());
        drop(old);
        assert!(take(&next, 10, true).is_some());
        assert!(take(&next, 100, false).is_some());
        assert!(!marker.exists());
        drop((next, gate));
    }

    let (path, _) = files(42);
    let hold = |bytes| hold_at(&path, bytes);

    // Reap both stale and live originals, then relock in place with and
    // without PID reuse. Only the original owner on the original file wins.
    #[derive(Debug)]
    enum Case {
        Stale,
        Unlink,
        Restart,
        MidSample,
        SameOwner,
    }
    use Case::*;
    for case in [Stale, Unlink, Restart, MidSample, SameOwner] {
        let mut old = (!matches!(case, Stale)).then_some(hold(60));
        // Crash during the token read. The new owner can relock only after join.
        let (client, _, _, at) = join(old.take_if(|_| matches!(case, MidSample)));
        let restarted = matches!(case, MidSample).then(|| hold(60));
        let held = matches!(case, Stale | Unlink).then(|| {
            drop(old.take());
            let held = take(&client, 60, false).unwrap();
            assert!(!path.exists());
            held
        });
        let keeps = matches!(case, SameOwner);
        relock(&path, &client, &take, &at, keeps, &case, || {
            drop((held, old));
            at(10);
            if matches!(case, Restart) {
                owner.fetch_add(1, Ordering::SeqCst);
            }
            restarted.unwrap_or_else(|| lock(&path).unwrap().unwrap())
        });
    }
}

/// Queue 70 behind a charge of 60. `replace` frees the 60 and gives the ledger's new lock,
/// which reserves 30 and queues later. That queue holds up the 70 only if it `keeps` the
/// old place. The 30 count in each case.
fn relock<L, C, P>(
    path: &std::path::Path,
    client: &C,
    take: &impl Fn(&C, u64, bool) -> Option<P>,
    at: &impl Fn(u64),
    keeps: bool,
    case: &dyn std::fmt::Debug,
    replace: impl FnOnce() -> L,
) {
    use std::fs;
    let marker = crate::admission::sidecar(path, "wait");
    at(1);
    assert!(take(client, 70, true).is_none());
    let replacement = replace();
    fs::write(path, b"30\n").unwrap();
    fs::write(&marker, b"[[10,0],[130,0]]").unwrap();
    at(250);
    if keeps {
        assert!(take(client, 70, true).is_none());
        fs::remove_file(&marker).unwrap();
    }
    assert!(take(client, 70, true).is_some(), "{case:?} with 70 free");
    assert!(take(client, 71, false).is_none());
    drop(replacement);
    assert!(take(client, 71, false).is_some());
}

/// A dead owner's child keeps its lock, and the PID is another process's before the join.
/// `open` gives the start token and the [`crate::admission::Holder`] to
/// `Predecessors::snapshot_held`.
pub fn legacy_reuse<L, C, P, T: Fn(u64)>(
    dir: &std::path::Path,
    lock: impl Fn(&std::path::Path) -> std::io::Result<Option<L>>,
    open: impl Fn(crate::admission::StartToken, crate::admission::Holder) -> (C, T),
    take: impl Fn(&C, u64, bool) -> Option<P>,
) {
    use std::fs;
    let path = dir.join(".pool.42.0");
    let marker = crate::admission::sidecar(&path, "wait");
    // The same reads, but for whose descriptor it is. A live owner keeps its place.
    for owner in [false, true] {
        let old = lock(&path).unwrap().unwrap();
        fs::write(&path, b"60\n").unwrap();
        fs::write(&marker, b"[[0,0],[120,0]]").unwrap();
        let (client, at) = open(
            Box::new(|pid| {
                assert_eq!(pid, 42);
                Ok(2)
            }),
            Box::new(move |pid, _| {
                assert_eq!(pid, 42);
                Ok(owner)
            }),
        );
        // The dead owner's queue holds up nothing. Its child's lock still reserves.
        assert_eq!(take(&client, 10, false).is_some(), !owner);
        assert!(take(&client, 41, false).is_none());
        relock(&path, &client, &take, &at, owner, &("owner", owner), || {
            drop(old);
            at(10);
            lock(&path).unwrap().unwrap()
        });
    }
}
