//! This process's limit on open files (hgl-ai#7576). The bridge holds a lock file for each
//! worker in hand, and pipes and connections for each turn that runs. The soft limit that a
//! service gets, 256 from launchd, runs out long before the host's hard one.
//!
//! The limits and the clamp are those of `units/cap/src/nofile.rs`. The programs that the
//! bridge starts for a turn keep the soft limit that the bridge was given ([`keep`]).
use std::{io, sync::OnceLock};

/// The limits that this process was given, once [`raise`] has changed them.
static GIVEN: OnceLock<Limits> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    soft: libc::rlim_t,
    hard: libc::rlim_t,
}

/// The soft limit to set: the hard limit, clamped by the platform's ceiling, and `None`
/// where the soft limit is already there or above.
fn target(at: Limits, ceiling: Option<libc::rlim_t>) -> Option<libc::rlim_t> {
    let want = ceiling.map_or(at.hard, |c| at.hard.min(c));
    (want > at.soft).then_some(want)
}

fn limits() -> io::Result<Limits> {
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
fn set(to: Limits) -> io::Result<()> {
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
    let Some(soft) = target(given, ceiling()) else {
        return Ok(());
    };
    set(Limits { soft, ..given })?;
    let _ = GIVEN.set(given);
    Ok(())
}

/// Raise the limit, and give the start line of the log with the one then in force. A
/// failure is said there and ends nothing.
pub(super) fn start() -> String {
    let raised = raise();
    line(raised, limits().map(|now| now.soft))
}

fn line(raised: io::Result<()>, soft: io::Result<libc::rlim_t>) -> String {
    let mut line = match soft {
        Ok(libc::RLIM_INFINITY) => "bridge: starting, with no limit on open files".to_owned(),
        Ok(soft) => format!("bridge: starting, with a limit of {soft} open files"),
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

/// The kernel's ceiling on a process's open files. macOS reports an infinite hard limit
/// and refuses a soft one above this.
#[cfg(target_os = "macos")]
fn ceiling() -> Option<libc::rlim_t> {
    let mut value: libc::c_int = 0;
    let mut len: libc::size_t = std::mem::size_of_val(&value);
    // SAFETY: the name is NUL-terminated; `value` and `len` are valid for the call.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let value = libc::rlim_t::try_from(value).ok();
    value.filter(|v| rc == 0 && *v > 0).or_else(|| {
        // SAFETY: sysconf reads a fixed kernel value and is thread-safe.
        let most = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        libc::rlim_t::try_from(most).ok().filter(|v| *v > 0)
    })
}

/// Linux takes the hard limit itself.
#[cfg(not(target_os = "macos"))]
fn ceiling() -> Option<libc::rlim_t> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_rises_to_what_the_host_allows_and_never_drops() {
        let to = |soft, hard, ceiling| target(Limits { soft, hard }, ceiling);
        assert_eq!(to(1024, 524_288, None), Some(524_288));
        assert_eq!(to(524_288, 524_288, None), None);
        // macOS: an infinite hard limit, of which the kernel takes no more than its ceiling.
        let infinite = libc::RLIM_INFINITY;
        assert_eq!(to(256, infinite, Some(245_760)), Some(245_760));
        assert_eq!(to(245_760, infinite, Some(245_760)), None);
        assert_eq!(to(infinite, infinite, Some(245_760)), None);
        assert_eq!(to(256, 10_240, Some(245_760)), Some(10_240));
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
