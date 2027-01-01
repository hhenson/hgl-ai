//! Darwin's process table can supply a birth time when libproc lists a
//! number but cannot report its generation outside the caller's sandbox.
//! Only use this to match observations across lists, never to signal.

use super::Entry;
use std::{collections::HashMap, io};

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

pub(super) fn mark_before(entries: &mut [Entry], births: &Births) {
    for entry in entries {
        entry.before = births.get(&entry.pid).and_then(|&(id, _)| id);
    }
}

pub(super) fn supplement(entries: &mut [Entry], births: &Births) {
    for entry in entries {
        if entry.identity.is_none()
            && let Some(&(Some(id), zombie)) = births.get(&entry.pid)
        {
            entry.identity = Some(id);
            entry.zombie = zombie;
        }
    }
}

// The first birth predates proc_listallpids. The single record is read
// after getsid, so a match covers both operations, even outside Seatbelt.
pub(super) fn unchanged(entry: Entry, after: &[u8]) -> bool {
    let Ok(row) = after.try_into() else {
        return false;
    };
    let (pid, id, _) = record(row);
    pid == entry.pid && id.is_some() && id == entry.before
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{PASSES, Seen, census, outside};
    use std::collections::HashSet;

    fn record(pid: u32, seconds: u64, status: u8) -> [u8; RECORD] {
        let mut bytes = [0; RECORD];
        bytes[..8].copy_from_slice(&seconds.to_ne_bytes());
        bytes[8..12].copy_from_slice(&123u32.to_ne_bytes());
        bytes[36] = status;
        bytes[40..44].copy_from_slice(&pid.to_ne_bytes());
        bytes
    }

    fn unknown(pid: u32) -> Entry {
        Entry {
            pid,
            identity: None,
            zombie: false,
            before: None,
        }
    }

    #[test]
    fn lost_child_blocks_delivery_and_empty_verification() {
        use std::cell::Cell;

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
                        mark_before(&mut entries, &births);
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
                    mark_before(&mut entries, &table_births(table, own).unwrap());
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
                    let mut entries = vec![
                        Entry {
                            pid: 7,
                            identity: Some(42),
                            zombie: false,
                            before: None,
                        },
                        unknown(8),
                        unknown(9),
                    ];
                    let table = [
                        record(6, 1, 2),
                        record(7, 2, 2),
                        record(8, times.next().unwrap(), 2),
                        record(9, 3, SZOMB),
                    ]
                    .concat();
                    let births = table_births(&table, (6, birth(1, 123).unwrap())).unwrap();
                    supplement(&mut entries, &births);
                    assert_eq!(entries[0].identity, Some(42));
                    assert!(entries[2].zombie);
                    Ok(entries)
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
            let mut entries = [unknown(8)];
            if let Some(births) = table_births(&table, (6, birth(1, 123).unwrap())) {
                supplement(&mut entries, &births);
            }
            assert!(entries[0].identity.is_none());
        }
    }
}
