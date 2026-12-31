//! Darwin's process table can supply a birth time when libproc lists a
//! number but cannot report its generation outside the caller's sandbox.
//! Only use this to match observations across lists, never to signal.

use super::Entry;
use std::collections::HashMap;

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

pub(super) fn supplement(entries: &mut [Entry], table: &[u8], own: (u32, u128)) {
    let mut births = HashMap::new();
    let (rows, remainder) = table.as_chunks::<RECORD>();
    if !remainder.is_empty() {
        return;
    }
    for row in rows {
        let pid = u32::from_ne_bytes(row[40..44].try_into().unwrap());
        let sec = u64::from_ne_bytes(row[..8].try_into().unwrap());
        let usec = u32::from_ne_bytes(row[8..12].try_into().unwrap());
        let zombie = row[36] == SZOMB;
        if pid != 0
            && births
                .insert(pid, (birth(sec, usec.into()), zombie))
                .is_some()
        {
            return;
        }
    }
    if births.get(&own.0) != Some(&(Some(own.1), false)) {
        return;
    }
    for entry in entries {
        if entry.identity.is_none()
            && let Some(&(Some(id), zombie)) = births.get(&entry.pid)
        {
            entry.identity = Some(id);
            entry.zombie = zombie;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Seen, census};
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
        }
    }

    #[test]
    fn hidden_outsider_needs_the_same_birth_across_the_list() {
        for second in [100, 101] {
            let mut times = [100, second].into_iter();
            let result = census(
                7,
                &mut HashSet::new(),
                || {
                    let mut entries = vec![
                        Entry {
                            pid: 7,
                            identity: Some(42),
                            zombie: false,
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
                    supplement(&mut entries, &table, (6, birth(1, 123).unwrap()));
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
                || Ok(()),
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
            supplement(&mut entries, &table, (6, birth(1, 123).unwrap()));
            assert!(entries[0].identity.is_none());
        }
    }
}
