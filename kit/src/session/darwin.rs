//! Darwin's process table can supply a birth time when libproc lists a
//! number but cannot report its generation outside the caller's sandbox.
//! Only use this to match observations across lists, never to signal.

use super::{Entry, Listing};
use std::{
    cell::{OnceCell, RefCell},
    cmp::Reverse,
    collections::{HashMap, HashSet},
    io,
    rc::Rc,
};

// LP64 kinfo_proc starts with extern_proc (Darwin sys/sysctl.h and
// sys/proc.h). Read p_starttime, p_stat and p_pid. Check the record stride
// and our own PID and birth against libproc before trusting the layout.
pub(super) const RECORD: usize = 648;
const SZOMB: u8 = 5; // Darwin sys/proc.h

pub(super) fn birth(sec: u64, usec: u64) -> Option<u128> {
    // The low 64 bits alone are reserved for libproc unique IDs.
    (sec > 0 && sec <= i64::MAX as u64 && usec < 1_000_000)
        .then_some((u128::from(sec) << 64) | u128::from(usec))
}

// Capture once across all sweeps. A retry must never adopt a replacement.
pub(super) fn reserve(
    read: impl Fn() -> io::Result<u128>,
) -> io::Result<impl Fn() -> io::Result<()>> {
    let original = read()?;
    Ok(move || {
        if read()? != original {
            return Err(io::Error::other("lost unreaped session leader"));
        }
        Ok(())
    })
}

pub(super) type Births = HashMap<u32, (Option<u128>, bool)>;

fn record(row: &[u8; RECORD]) -> (u32, Option<u128>, bool) {
    let pid = u32::from_ne_bytes(row[40..44].try_into().unwrap());
    let sec = u64::from_ne_bytes(row[..8].try_into().unwrap());
    let usec = u32::from_ne_bytes(row[8..12].try_into().unwrap());
    (pid, birth(sec, usec.into()), row[36] == SZOMB)
}

pub(super) fn table_births(table: &[u8], own: (u32, u128)) -> Option<Births> {
    let mut births = HashMap::new();
    let (rows, remainder) = table.as_chunks::<RECORD>();
    if !remainder.is_empty() {
        return None;
    }
    for row in rows {
        let (pid, id, zombie) = record(row);
        if pid != 0 && births.insert(pid, (id, zombie)).is_some() {
            return None;
        }
    }
    if births.get(&own.0) != Some(&(Some(own.1), false)) {
        return None;
    }
    Some(births)
}

/// The birth in the single record of `pid`, and whether it is a zombie.
pub(super) fn row_birth(pid: u32, row: &[u8]) -> Option<(u128, bool)> {
    let (found, id, zombie) = record(row.try_into().ok()?);
    (found == pid).then_some((id?, zombie))
}

/// What the lists read of the host. An identity or a birth comes with whether its
/// process is a zombie.
pub(super) trait Host {
    fn pids(&self) -> io::Result<Vec<u32>>;
    /// From libproc, which can refuse: the unique ID, or the birth of a zombie.
    fn identity(&self, pid: u32) -> Option<(u128, bool)>;
    /// From the process table, for one process.
    fn birth(&self, pid: u32) -> Option<(u128, bool)>;
    /// From the process table, for all of about `count` processes.
    fn births(&self, count: usize) -> Option<Births>;
}

/// A process as it was before a list. What still has this birth after the list held its
/// PID in between, so it is the process listed.
#[derive(Clone, Copy, Default)]
struct Sighting {
    round: usize,
    birth: Option<u128>,
    dead: bool,
    // The last identity given out for the PID while it was alive.
    identity: Option<u128>,
}

/// The lists of one sweep. On a busy host processes start and end all the time, and one
/// that does so between the sighting, the list and its inspection spoils the pass. So
/// sight only what is new, right before the list, and inspect the newest first: the
/// short-lived are among them. Each process is read only when it is asked for.
pub(super) fn lists<'a>(host: impl Host + 'a) -> impl FnMut() -> io::Result<Listing<'a>> {
    let host = Rc::new(host);
    let seen = Rc::new(RefCell::new(HashMap::<u32, Sighting>::new()));
    let mut round = 0;
    move || {
        round += 1;
        let mut sightings = seen.borrow_mut();
        // The first pass verifies nothing, so it needs no evidence from before its list.
        if round > 1 {
            for pid in host.pids()? {
                sightings.entry(pid).or_insert_with(|| {
                    let found = host.birth(pid);
                    Sighting {
                        round,
                        birth: found.map(|(id, _)| id),
                        dead: found.is_some_and(|(_, zombie)| zombie),
                        identity: None,
                    }
                });
            }
        }
        let mut pids = host.pids()?;
        let listed: HashSet<_> = pids.iter().copied().collect();
        sightings.retain(|pid, _| listed.contains(pid));
        if round == 1 {
            sightings.extend(pids.iter().map(|&pid| (pid, Sighting::default())));
        }
        // Those without a sighting started last.
        pids.sort_by_key(|pid| Reverse(sightings.get(pid).map_or(usize::MAX, |s| s.round)));
        drop(sightings);

        let (host, seen, count) = (host.clone(), seen.clone(), pids.len());
        let table = OnceCell::new();
        Ok(Listing(Box::new(pids.into_iter().map(move |pid| {
            let mut seen = seen.borrow_mut();
            let sighting = seen.get(&pid).copied();
            let fresh = sighting.is_none_or(|s| s.round == round);
            let sighting = sighting.unwrap_or_default();
            // Seatbelt permits listpids and sysctl-read but can restrict pidinfo to the
            // same sandbox. One record is quick, and the whole table is for the many.
            let from_table = || {
                if fresh || sighting.dead {
                    return host.birth(pid);
                }
                let births = table.get_or_init(|| host.births(count)).as_ref()?;
                let &(id, zombie) = births.get(&pid)?;
                Some((id?, zombie))
            };
            let libproc = if sighting.dead {
                None
            } else {
                host.identity(pid)
            };
            // Keep the PID without an identity: a verified member is still signalled, and
            // missing evidence leaves the pass inconclusive.
            let mut entry = Entry {
                before: sighting.birth,
                ..Entry::unidentified(pid)
            };
            if let Some((id, zombie)) = libproc.or_else(from_table) {
                entry.identity = Some(id);
                entry.zombie = zombie;
            }
            if !entry.zombie {
                if let Some(s) = seen.get_mut(&pid) {
                    s.identity = entry.identity;
                }
            } else if entry.identity == sighting.birth {
                // The same process since the sighting, so the identity given out in
                // between was its own, and what that settled still holds.
                entry.dead_before = sighting.dead;
                entry.identity = sighting.identity.or(entry.identity);
            }
            Ok(entry)
        }))))
    }
}

// The sighting predates proc_listallpids. The single record is read
// after getsid, so a match covers both operations, even outside Seatbelt.
pub(super) fn unchanged(entry: Entry, after: &[u8]) -> bool {
    same_birth(entry, row_birth(entry.pid, after))
}

// Two missing births are no match.
fn same_birth(entry: Entry, after: Option<(u128, bool)>) -> bool {
    after.is_some_and(|(id, _)| Some(id) == entry.before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{PASSES, Seen, census, dead, outside};
    use std::cell::Cell;

    fn record(pid: u32, seconds: u64, status: u8) -> [u8; RECORD] {
        let mut bytes = [0; RECORD];
        bytes[..8].copy_from_slice(&seconds.to_ne_bytes());
        bytes[8..12].copy_from_slice(&123u32.to_ne_bytes());
        bytes[36] = status;
        bytes[40..44].copy_from_slice(&pid.to_ne_bytes());
        bytes
    }

    fn unknown(pid: u32) -> Entry {
        Entry::unidentified(pid)
    }

    #[test]
    fn lost_child_blocks_delivery_and_empty_verification() {
        for replacement in [None, birth(3, 123)] {
            let current = Cell::new(birth(2, 123));
            let read = || current.get().ok_or_else(|| io::Error::other("reaped"));
            let held = reserve(read).unwrap();
            for live in [true, false] {
                let result = census(
                    2,
                    7,
                    &mut HashSet::new(),
                    || {
                        Ok(vec![
                            Entry {
                                identity: birth(2, 123),
                                ..unknown(7)
                            },
                            unknown(8),
                        ])
                    },
                    |entry, _| {
                        if entry.pid == 7 {
                            return Ok(Seen::NewlyDead);
                        }
                        current.set(replacement);
                        Ok(if live { Seen::Live(8) } else { Seen::Inherited })
                    },
                    &held,
                    |_| panic!("lost leader"),
                );
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn launch_between_passes_needs_the_same_birth_after_getsid() {
        for (pid, sec, sid, empty) in [
            (9, 3, 2, true),
            (9, 4, 2, false),
            (8, 3, 2, false),
            // After the second list, 9 forks another member and calls
            // setsid. Its unchanged birth cannot rule out that child.
            (9, 3, 9, false),
        ] {
            let mut lists =
                [vec![unknown(7), unknown(8)], vec![unknown(7), unknown(9)]].into_iter();
            let before = [record(6, 1, 2), record(7, 2, 2), record(9, 3, 2)].concat();
            let births = table_births(&before, (6, birth(1, 123).unwrap())).unwrap();
            let result = census(
                2,
                7,
                &mut HashSet::new(),
                || {
                    let mut entries = lists.next().unwrap();
                    entries[0].identity = Some(42);
                    if entries[1].pid == 9 {
                        entries[1].before = births[&9].0;
                    }
                    Ok(entries)
                },
                |entry, verifying| {
                    if entry.pid == 7 {
                        return Ok(Seen::<()>::NewlyDead);
                    }
                    if entry.pid == 8 {
                        // The first member exited and may have forked 9.
                        return Ok(Seen::Missing);
                    }
                    Ok(outside(entry.pid, sid, || {
                        verifying && unchanged(entry, &record(pid, sec, 2))
                    }))
                },
                reserve(|| Ok(birth(2, 123).unwrap())).unwrap(),
                |_| panic!("signal to outsider"),
            );
            assert_eq!(matches!(result, Ok(true)), empty);
        }
    }

    #[test]
    fn an_exit_during_verification_needs_another_list_with_its_own_births() {
        // 9 exits after the second list. 10 started since, and only a birth
        // from before the third list shows that it was the process listed.
        for (fresh, empty) in [(true, true), (false, false)] {
            let mut lists = [8, 9, 10].into_iter();
            let old = [record(6, 1, 2), record(7, 2, 2), record(9, 3, 2)].concat();
            let new = [record(6, 1, 2), record(7, 2, 2), record(10, 4, 2)].concat();
            let own = (6, birth(1, 123).unwrap());
            let result = census(
                if empty { PASSES } else { 3 },
                7,
                &mut HashSet::new(),
                || {
                    let pid = lists.next().unwrap();
                    let mut entries = vec![unknown(7), unknown(pid)];
                    entries[0].identity = Some(42);
                    let table = if pid == 10 && fresh { &new } else { &old };
                    let births = table_births(table, own).unwrap();
                    entries[1].before = births.get(&pid).and_then(|b| b.0);
                    Ok(entries)
                },
                |entry, verifying| {
                    Ok(match entry.pid {
                        7 => Seen::<()>::NewlyDead,
                        10 => outside(10, 2, || verifying && unchanged(entry, &record(10, 4, 2))),
                        _ => Seen::Missing,
                    })
                },
                || Ok(()),
                |_| panic!("signal to outsider"),
            );
            assert_eq!(matches!(result, Ok(true)), empty);
        }
    }

    // A host at the moment of each read: `at` counts them. A process is listed from its
    // start until it is reaped, and is a zombie from its end.
    struct Fake {
        at: Cell<u64>,
        processes: Vec<Life>,
        // Seatbelt refuses libproc's reads of other processes.
        refused: bool,
    }

    struct Life {
        pid: u32,
        start: u64,
        end: u64,
        reaped: u64,
    }

    impl Fake {
        fn new(processes: Vec<Life>, refused: bool) -> Self {
            Self {
                at: Cell::new(10),
                processes,
                refused,
            }
        }

        fn now(&self) -> impl Iterator<Item = &Life> {
            let at = self.at.get();
            self.at.set(at + 1);
            let listed = move |p: &&Life| p.start <= at && at < p.reaped;
            self.processes.iter().rev().filter(listed)
        }

        fn find(&self, pid: u32) -> Option<(u64, bool)> {
            let at = self.at.get();
            let p = self.now().find(|p| p.pid == pid)?;
            Some((p.start, p.end <= at))
        }

        // As `member` does for a process of session 2: getsid is one read, and the birth
        // after it another.
        fn inspect(&self, entry: Entry, verifying: bool) -> Seen<()> {
            if entry.zombie {
                return dead(entry);
            }
            match self.find(entry.pid) {
                None => Seen::Missing,
                Some((_, true)) => Seen::NewlyDead,
                Some(_) => outside(entry.pid, 2, || {
                    verifying && same_birth(entry, Host::birth(&self, entry.pid))
                }),
            }
        }
    }

    impl Host for &Fake {
        fn pids(&self) -> io::Result<Vec<u32>> {
            Ok(self.now().map(|p| p.pid).collect())
        }

        fn identity(&self, pid: u32) -> Option<(u128, bool)> {
            let (start, zombie) = self.find(pid)?;
            if self.refused {
                None
            } else if zombie {
                Some((birth(start, 0)?, true))
            } else {
                Some((start.into(), false))
            }
        }

        fn birth(&self, pid: u32) -> Option<(u128, bool)> {
            let (start, zombie) = self.find(pid)?;
            Some((birth(start, 0)?, zombie))
        }

        fn births(&self, _: usize) -> Option<Births> {
            let at = self.at.get();
            let row = |p: &Life| (p.pid, (birth(p.start, 0), p.end <= at));
            Some(self.now().map(row).collect())
        }
    }

    const EVER: u64 = u64::MAX;

    fn life(pid: u32, start: u64, end: u64, reaped: u64) -> Life {
        Life {
            pid,
            start,
            end,
            reaped,
        }
    }

    #[test]
    fn processes_that_start_and_end_all_the_time_do_not_block_verification() {
        for refused in [false, true] {
            // The leader of session 7 is a zombie, and nobody else is in it.
            let mut processes = vec![life(7, 1, 2, EVER)];
            processes.extend((100..400).map(|pid| life(pid, 1, EVER, EVER)));
            // One starts every 61 reads, and a pass has over 300.
            processes.extend((0..1000).map(|n| {
                let start = 5 + 61 * u64::from(n);
                life(2000 + n, start, start + 183, start + 193)
            }));
            let fake = &Fake::new(processes, refused);
            let empty = census(
                PASSES,
                7,
                &mut HashSet::new(),
                lists(fake),
                |entry, verifying| Ok(fake.inspect(entry, verifying)),
                || Ok(()),
                |_| panic!("no live member"),
            );
            assert!(empty.unwrap());
            assert!(fake.at.get() < 61_000, "the launches had stopped");
        }
    }

    // The entry of 9 in the second list. The first list is read 10, and its entries are
    // 11 and 12. The sighting is the list 13 and the birth 14, the second list is 15, and
    // 9 is read at 16. If 9 starts at 14 it has no sighting, and each comes one read earlier.
    fn second(nine: Life) -> Entry {
        let others = [life(7, 1, 2, EVER), life(8, 1, EVER, EVER)];
        let fake = Fake::new(others.into_iter().chain([nine]).collect(), false);
        let mut lists = lists(&fake);
        assert_eq!(lists().unwrap().0.count(), 2);
        let entry = lists().unwrap().0.next().unwrap().unwrap();
        assert_eq!(entry.pid, 9, "the newest is read first");
        entry
    }

    #[test]
    fn only_evidence_from_before_the_list_counts() {
        let covered = |nine| matches!(dead::<()>(second(nine)), Seen::DeadBefore);
        assert!(covered(life(9, 13, 14, EVER)));
        // It was alive at its sighting, or started later, and can have forked after the list.
        assert!(!covered(life(9, 13, 15, EVER)));
        assert!(!covered(life(9, 14, 15, EVER)));
        assert!(second(life(9, 13, EVER, EVER)).before.is_some());
        assert!(second(life(9, 14, EVER, EVER)).before.is_none());
    }

    #[test]
    fn an_outsider_needs_a_birth_on_both_sides_of_the_list() {
        for (start, reaped, inherited) in [
            (13, EVER, true),
            // Sighted at 14, listed at 15 and read at 16. getsid is 17, and the birth after
            // it fails at 18.
            (13, 18, false),
            // Not sighted, so each comes one read earlier. The birth is there, or fails.
            (14, EVER, false),
            (14, 17, false),
        ] {
            let others = [life(7, 1, 2, EVER), life(8, 1, EVER, EVER)];
            let nine = life(9, start, reaped, reaped);
            let fake = Fake::new(others.into_iter().chain([nine]).collect(), false);
            let mut lists = lists(&fake);
            assert_eq!(lists().unwrap().0.count(), 2);
            let entry = lists().unwrap().0.next().unwrap().unwrap();
            assert_eq!((entry.pid, entry.before.is_some()), (9, start == 13));
            match fake.inspect(entry, true) {
                Seen::Inherited => assert!(inherited),
                Seen::Outside => assert!(!inherited),
                _ => panic!("getsid found 9 alive"),
            }
        }
    }

    #[test]
    fn a_zombie_keeps_the_identity_that_it_had_alive() {
        for replaced in [false, true] {
            // 9 is read alive at 16, and two more reads end that pass. The third list has
            // it dead, or has a later process dead at its PID.
            let mut processes = vec![life(7, 1, 2, EVER), life(8, 1, EVER, EVER)];
            if replaced {
                processes.extend([life(9, 13, 18, 18), life(9, 18, 19, EVER)]);
            } else {
                processes.push(life(9, 13, 18, EVER));
            }
            let fake = Fake::new(processes, false);
            let mut lists = lists(&fake);
            let mut nine = Vec::new();
            for _ in 0..3 {
                let entries = lists().unwrap().0.map(Result::unwrap);
                nine.extend(entries.filter(|e| e.pid == 9));
            }
            assert!(!nine[0].zombie && nine[1].zombie);
            assert_eq!(nine[0].identity == nine[1].identity, !replaced);
        }
    }

    #[test]
    fn hidden_outsider_needs_the_same_birth_across_the_list() {
        for second in [100, 101] {
            let mut times = [100, second].into_iter();
            let held = reserve(|| Ok(birth(2, 123).unwrap())).unwrap();
            let result = census(
                2,
                7,
                &mut HashSet::new(),
                || {
                    let table = [
                        record(6, 1, 2),
                        record(7, 2, 2),
                        record(8, times.next().unwrap(), 2),
                        record(9, 3, SZOMB),
                    ]
                    .concat();
                    let births = table_births(&table, (6, birth(1, 123).unwrap())).unwrap();
                    let entries = [7, 8, 9].map(|pid| Entry {
                        identity: births[&pid].0,
                        zombie: births[&pid].1,
                        ..unknown(pid)
                    });
                    assert!(entries[2].zombie);
                    Ok(Vec::from(entries))
                },
                |entry, _| {
                    Ok(if entry.pid == 7 || entry.zombie {
                        Seen::<()>::NewlyDead
                    } else {
                        Seen::Outside
                    })
                },
                held,
                |_| panic!("no live member"),
            );
            if second == 100 {
                assert!(result.unwrap());
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn incomplete_or_mismatched_table_supplies_no_identity() {
        let ours = record(6, 1, 2);
        let other = record(8, 2, 2);
        for table in [
            [ours, other].concat()[..2 * RECORD - 1].to_vec(),
            [record(6, 2, 2), other].concat(),
            [ours, other, other].concat(),
            [ours, record(8, 0, 2)].concat(),
        ] {
            let births = table_births(&table, (6, birth(1, 123).unwrap()));
            assert!(births.is_none_or(|births| births[&8].0.is_none()));
        }
    }
}
