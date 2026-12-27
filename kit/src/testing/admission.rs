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
pub fn legacy<L, C, P, T: Fn(u64)>(
    dir: &std::path::Path,
    lock: impl Fn(&std::path::Path) -> std::io::Result<Option<L>>,
    open: impl Fn(crate::admission::StartToken) -> (C, C, std::path::PathBuf, T),
    take: impl Fn(&C, u64, bool) -> Option<P>,
) {
    use std::fs;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let path = dir.join(".pool.42.0");
    let marker = dir.join(".wait.pool.42.0");
    let hold = |bytes| {
        let guard = lock(&path).unwrap().unwrap();
        fs::write(&path, format!("{bytes}\n")).unwrap();
        guard
    };
    let owner = Arc::new(AtomicU64::new(1));
    let join = || {
        let owner = owner.clone();
        open(Box::new(move |pid| {
            assert_eq!(pid, 42);
            Ok(owner.load(Ordering::SeqCst))
        }))
    };

    // A torn marker still blocks ordinary steps. A gate counts the full charge.
    let old = hold(60);
    let (next, gate, ledger, _) = join();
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

    // Reap both stale and live originals, then relock in place with and
    // without PID reuse. Only the original owner on the original file wins.
    enum Case {
        Stale,
        Unlink,
        Restart,
        SameOwner,
    }
    use Case::*;
    for case in [Stale, Unlink, Restart, SameOwner] {
        let mut old = (!matches!(case, Stale)).then_some(hold(60));
        let (client, _, _, at) = join();
        let held = matches!(case, Stale | Unlink).then(|| {
            drop(old.take());
            let held = take(&client, 60, false).unwrap();
            assert!(!path.exists());
            held
        });
        at(1);
        assert!(take(&client, 70, true).is_none());
        drop((held, old));
        at(10);
        if matches!(case, Restart) {
            owner.fetch_add(1, Ordering::SeqCst);
        }
        let replacement = hold(30);
        fs::write(&marker, b"[[10,0],[130,0]]").unwrap();
        at(250);
        if matches!(case, SameOwner) {
            assert!(take(&client, 70, true).is_none());
            fs::remove_file(&marker).unwrap();
        }
        drop(take(&client, 70, true).expect("70 free"));
        assert!(take(&client, 71, false).is_none());
        drop(replacement);
        assert!(take(&client, 71, false).is_some());
    }
}
