//! Read and raise the process-wide open-file limit at startup.

use std::io;

/// The soft and hard `RLIMIT_NOFILE` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    // new-copy: exception: hgl-ai#7637 migrates bridge to the kit in a separate change.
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

/// Read this process's current open-file limits.
pub fn limits() -> io::Result<Limits> {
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

/// Set this process's open-file limits. Async-signal-safe between fork and exec.
pub fn set(to: Limits) -> io::Result<()> {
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

/// Raise the soft limit from a snapshot of this process's current limits.
/// Call at startup, before any other code can change the process-wide limits.
/// Returns the resulting soft limit if it increased.
pub fn raise(given: Limits) -> io::Result<Option<libc::rlim_t>> {
    climb(given, set)?;
    let after = limits()?.soft;
    Ok((after > given.soft).then_some(after))
}

/// The limit that the kernel goes by. macOS can keep a soft limit over its own ceiling, also an
/// infinite one, and goes by the lower of the two: `getdtablesize` gives that. Elsewhere it is
/// the soft limit.
pub fn in_force() -> io::Result<libc::rlim_t> {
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
}
