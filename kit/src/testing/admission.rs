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
