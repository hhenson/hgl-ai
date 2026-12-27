//! What marks each process of a run where its environment tells nothing (hgl-ai#6097).
//!
//! A program that closes itself to others, one in another namespace and all outside the
//! sandbox of whoever looks have an environment that may not be read, so that alone says
//! nothing. But each process of a run inherits its limits: across a fork, an exec, a new
//! session, a lost parent and an empty environment. Any process may read them. So the run
//! has a soft limit of realtime CPU time that no other run has. It is above 70000 years,
//! and only holds a process of a realtime class: it limits nothing.
use anyhow::{Result, ensure};
use std::io;

/// The mark of the run with this ID, in microseconds. None for an ID that no role made.
pub(super) fn of(run: &str) -> Option<u64> {
    let id = u64::from_str_radix(run.get(..15)?, 16).ok()?;
    Some((1 << 61) | id)
}

/// Whether `/proc/PID/limits`, as read, has the mark as the soft limit.
pub(super) fn has(limits: &[u8], mark: u64) -> bool {
    String::from_utf8_lossy(limits)
        .lines()
        .find_map(|line| line.strip_prefix("Max realtime timeout"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        == Some(mark)
}

/// Sets the mark in the new process, before its exec. It fails the launch where it cannot.
pub(super) fn set(mark: u64) -> Result<impl FnMut() -> io::Result<()> + Send + Sync + 'static> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes the struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &mut limit) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // The hard limit stays, so a run inside a run can have a mark of its own.
    ensure!(
        limit.rlim_max >= mark,
        "the hard limit of realtime CPU time (RLIMIT_RTTIME) leaves no room to mark a run"
    );
    limit.rlim_cur = mark;
    Ok(move || {
        // SAFETY: setrlimit is a plain system call that only reads the struct.
        if unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

#[test]
fn only_the_soft_realtime_limit_of_the_same_run_is_its_mark() {
    let run = "0123456789abcdef0123456789abcdef";
    let mark = of(run).unwrap();
    let limits = |soft: &str, hard: &str| {
        format!(
            "Limit                     Soft Limit           Hard Limit           Units     \n\
             Max realtime priority     0                    0                    \n\
             Max realtime timeout      {soft:<20} {hard:<20} us        \n"
        )
    };
    let own = mark.to_string();
    assert!(has(limits(&own, "unlimited").as_bytes(), mark));
    assert!(!has(limits("unlimited", &own).as_bytes(), mark));
    assert!(!has(limits("unlimited", "unlimited").as_bytes(), mark));
    // One that has ended has none.
    assert!(!has(b"", mark));
    let other = of("1123456789abcdef0123456789abcdef").unwrap();
    assert!(!has(
        limits(&other.to_string(), "unlimited").as_bytes(),
        mark
    ));
    // The highest one is below what the kernel shows as unlimited.
    assert!(of("ffffffffffffffffffffffffffffffff").unwrap() < i64::MAX as u64);
    assert_eq!(of("previous-run"), None);
}
