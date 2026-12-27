//! A mark that each process of a run inherits (hgl-ai#6097): across a fork, an exec, a new
//! session, a lost parent and an empty environment. It is what tells before anything of
//! the run was seen (`ties.rs`), and any process may read it.
//!
//! It is a limit of realtime CPU time above 70000 years, so it limits nothing. It is set
//! only where the account has no hard limit, and a soft one that there is stays as it is.
//! A process can change its limits, so to have no mark is no evidence.
use std::io;

/// The mark of the run with this ID, in microseconds. None for an ID that no role made.
pub(super) fn of(run: &str) -> Option<u64> {
    let id = u64::from_str_radix(run.get(..15)?, 16).ok()?;
    Some((1 << 61) | id)
}

/// Whether `/proc/PID/limits`, as read, has the mark.
pub(super) fn has(limits: &[u8], mark: u64) -> bool {
    String::from_utf8_lossy(limits)
        .lines()
        .find_map(|line| line.strip_prefix("Max realtime timeout"))
        .is_some_and(|rest| {
            rest.split_whitespace()
                .take(2)
                .any(|limit| limit.parse() == Ok(mark))
        })
}

/// The limit with the mark, or none where that would change what an account has set.
fn marked(now: libc::rlimit, mark: u64) -> Option<libc::rlimit> {
    (now.rlim_max == libc::RLIM_INFINITY).then(|| libc::rlimit {
        rlim_cur: now.rlim_cur.min(mark),
        rlim_max: mark,
    })
}

/// Sets the mark in the new process, before its exec, where there is room for one.
pub(super) fn set(mark: u64) -> io::Result<impl FnMut() -> io::Result<()> + Send + Sync> {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes the struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &mut now) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let limit = marked(now, mark);
    Ok(move || {
        let Some(limit) = &limit else { return Ok(()) };
        // SAFETY: setrlimit is a plain system call that only reads the struct.
        if unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

#[test]
fn only_a_realtime_limit_of_the_same_run_is_its_mark() {
    let mark = of("0123456789abcdef0123456789abcdef").unwrap();
    let limits = |soft: &str, hard: &str| {
        format!(
            "Limit                     Soft Limit           Hard Limit           Units     \n\
             Max realtime priority     0                    0                    \n\
             Max realtime timeout      {soft:<20} {hard:<20} us        \n"
        )
    };
    let own = mark.to_string();
    assert!(has(limits(&own, &own).as_bytes(), mark));
    assert!(has(limits("200000", &own).as_bytes(), mark));
    assert!(!has(limits("unlimited", "unlimited").as_bytes(), mark));
    // One that has ended has none.
    assert!(!has(b"", mark));
    let other = of("1123456789abcdef0123456789abcdef").unwrap().to_string();
    assert!(!has(limits(&other, &other).as_bytes(), mark));
    // The highest one is below what the kernel shows as unlimited.
    assert!(of("ffffffffffffffffffffffffffffffff").unwrap() < i64::MAX as u64);
    assert_eq!(of("previous-run"), None);
}

#[test]
fn a_limit_that_the_account_has_stays() {
    let mark = of("0123456789abcdef0123456789abcdef").unwrap();
    let none = libc::RLIM_INFINITY;
    let set = |rlim_cur, rlim_max| {
        let limit = marked(libc::rlimit { rlim_cur, rlim_max }, mark)?;
        Some((limit.rlim_cur, limit.rlim_max))
    };
    assert_eq!(set(none, none), Some((mark, mark)));
    assert_eq!(set(200_000, none), Some((200_000, mark)));
    assert_eq!(set(200_000, 1_000_000), None);
}
