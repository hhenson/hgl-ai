//! This process's limit on open files (hgl-ai#7576). The bridge holds a lock file for each
//! worker in hand, and pipes and connections for each turn that runs. The soft limit that a
//! service gets, 256 from launchd, runs out long before the host's hard one.
//!
//! A hard limit is not always one that the kernel takes as a soft one: launchd states an
//! infinite one, and macOS refuses more than its own ceiling. So the kernel is asked by
//! trying ([`climb`]), on each platform alike. A limit that it takes need not be the one that
//! it goes by, so the start line has what is in force ([`in_force`]). The programs that the
//! bridge starts keep the soft limit that the bridge was given ([`keep`]).
use std::{io, sync::OnceLock};

/// The limits that this process was given, once [`raise`] was to change them.
static GIVEN: OnceLock<Limits> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub soft: libc::rlim_t,
    pub hard: libc::rlim_t,
}

/// Raise the soft limit from `given` to the highest that `set` takes, and give that. A
/// limit that is too high is `EINVAL`, and leaves the last one that was taken.
fn climb(given: Limits, mut set: impl FnMut(Limits) -> io::Result<()>) -> io::Result<libc::rlim_t> {
    let mut takes = |soft| match set(Limits { soft, ..given }) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(false),
        Err(error) => Err(error),
    };
    if given.soft >= given.hard {
        return Ok(given.soft);
    }
    if takes(given.hard)? {
        return Ok(given.hard);
    }
    let (mut taken, mut refused) = (given.soft, given.hard);
    while refused - taken > 1 {
        let soft = taken + (refused - taken) / 2;
        if takes(soft)? {
            taken = soft;
        } else {
            refused = soft;
        }
    }
    Ok(taken)
}

pub(super) fn limits() -> io::Result<Limits> {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `now` is a valid rlimit to write into.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut now) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Limits {
        soft: now.rlim_cur,
        hard: now.rlim_max,
    })
}

/// Async-signal-safe: [`keep`] calls it between fork and exec.
pub(super) fn set(to: Limits) -> io::Result<()> {
    let to = libc::rlimit {
        rlim_cur: to.soft,
        rlim_max: to.hard,
    };
    // SAFETY: `to` is a valid rlimit for this process's own limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &to) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Raise this process's soft limit to what the host allows. The hard limit stays.
fn raise() -> io::Result<()> {
    let given = limits()?;
    // Before the first try: also a raise that fails half-way is not for the programs.
    let _ = GIVEN.set(given);
    climb(given, set).map(|_| ())
}

/// The limit that the kernel goes by. macOS can keep a soft limit over its own ceiling, also an
/// infinite one, and goes by the lower of the two: `getdtablesize` gives that. Elsewhere it is
/// the soft limit.
pub(super) fn in_force() -> io::Result<libc::rlim_t> {
    let soft = limits()?.soft;
    // SAFETY: the call takes nothing and only reads this process's limit.
    let table = unsafe { libc::getdtablesize() };
    Ok(lower(soft, table))
}

/// `table` has no more than its type holds, and is no answer where it is not positive.
fn lower(soft: libc::rlim_t, table: libc::c_int) -> libc::rlim_t {
    match libc::rlim_t::try_from(table) {
        Ok(table) if table > 0 => soft.min(table),
        _ => soft,
    }
}

/// Raise the limit, and give the start line of the log with the one then in force. A
/// failure is said there and ends nothing.
pub(super) fn start() -> String {
    let raised = raise();
    line(raised, in_force())
}

fn line(raised: io::Result<()>, limit: io::Result<libc::rlim_t>) -> String {
    let mut line = match limit {
        Ok(libc::RLIM_INFINITY) => "bridge: starting, with no limit on open files".to_owned(),
        Ok(limit) => format!("bridge: starting, with a limit of {limit} open files"),
        Err(error) => format!("bridge: starting, with an unknown limit on open files ({error})"),
    };
    if let Err(error) = raised {
        line += &format!("; it could not be raised: {error}");
    }
    line
}

/// Have `command` run under the soft limit that this process was given.
pub(super) fn keep(command: &mut tokio::process::Command) {
    let Some(given) = GIVEN.get().copied() else {
        return;
    };
    // SAFETY: the closure makes one async-signal-safe call and allocates nothing.
    unsafe { command.pre_exec(move || set(given)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_rises_to_what_the_host_allows_and_never_drops() {
        // The kernel takes a soft limit up to `ceiling`, as macOS does.
        let climbs = |soft, hard, ceiling| {
            let mut now = soft;
            let mut tries = 0;
            let most = climb(Limits { soft, hard }, |to| {
                tries += 1;
                assert_eq!(to.hard, hard);
                assert!(to.soft > now, "a try below what was taken");
                if to.soft > ceiling {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                now = to.soft;
                Ok(())
            });
            assert_eq!(most.unwrap(), now);
            assert!(tries <= 65, "{tries}");
            now
        };
        let infinite = libc::RLIM_INFINITY;
        assert_eq!(climbs(1024, 524_288, infinite), 524_288);
        assert_eq!(climbs(524_288, 524_288, infinite), 524_288);
        assert_eq!(climbs(256, infinite, 245_760), 245_760);
        assert_eq!(climbs(245_760, infinite, 245_760), 245_760);
        assert_eq!(climbs(256, 10_240, 245_760), 10_240);
        assert_eq!(climbs(infinite, infinite, 245_760), infinite);

        let given = Limits {
            soft: 256,
            hard: 1024,
        };
        let refused = climb(given, |_| Err(io::Error::from_raw_os_error(libc::EPERM)));
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(libc::EPERM));
    }

    /// macOS takes a soft limit over its ceiling, and goes by the ceiling.
    #[test]
    fn the_limit_in_force_is_the_lower_of_the_soft_one_and_the_kernels() {
        assert_eq!(lower(libc::RLIM_INFINITY, 245_760), 245_760);
        assert_eq!(lower(1_048_576, 245_760), 245_760);
        assert_eq!(lower(1024, 1024), 1024);
        assert_eq!(lower(1024, 245_760), 1024);
        for none in [0, -1] {
            assert_eq!(lower(1024, none), 1024);
        }
    }

    #[test]
    fn the_start_line_names_the_limit_in_force_and_a_failed_raise() {
        let refused = || io::Error::from_raw_os_error(libc::EPERM);
        assert_eq!(
            line(Ok(()), Ok(245_760)),
            "bridge: starting, with a limit of 245760 open files"
        );
        let failed = line(Err(refused()), Ok(256));
        assert!(failed.contains("a limit of 256 open files"), "{failed}");
        assert!(failed.contains("could not be raised"), "{failed}");
        assert!(line(Ok(()), Ok(libc::RLIM_INFINITY)).contains("no limit"));
        assert!(line(Ok(()), Err(refused())).contains("unknown limit"));
    }

    crate::integration_items!("src_nofile_tests.rs");
}
