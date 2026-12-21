//! The file-descriptor limit a capped command inherits (hgl-ai#1157, hgl-ai#1146).
//!
//! Many steps fan out: a test binary starts a `nats-server` and several `git` processes
//! per test, in parallel. A soft `RLIMIT_NOFILE` of 1024, the common login and service
//! default, runs out long before the host's hard limit does, and the step fails with
//! EMFILE for reasons that have nothing to do with the change under test. Raising the
//! soft limit to the hard one at startup lets every step inherit the host's allowance.
//!
//! macOS reports an infinite hard limit (as launchd does for its jobs) while the kernel
//! caps a process at `kern.maxfilesperproc` and refuses a larger soft limit, so the
//! target is clamped to the kernel's real ceiling there. A failed raise is the caller's
//! to report and is never fatal: the step keeps the limit it inherited.

use std::io;

/// This process's soft and hard `RLIMIT_NOFILE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub soft: u64,
    pub hard: u64,
}

/// The soft limit to set: the hard limit, clamped by the platform's ceiling where the
/// hard limit is infinite, and `None` when the soft limit is already at or above it.
fn target(soft: u64, hard: u64, ceiling: Option<u64>) -> Option<u64> {
    let want = ceiling.map_or(hard, |c| hard.min(c));
    (want > soft).then_some(want)
}

/// Read this process's `RLIMIT_NOFILE`.
pub fn limits() -> io::Result<Limits> {
    let mut cur = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `cur` is a valid rlimit to write into.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut cur) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Limits {
        soft: cur.rlim_cur,
        hard: cur.rlim_max,
    })
}

/// Raise this process's soft `RLIMIT_NOFILE` to the hard limit (clamped where the
/// platform cannot accept it), so children inherit it. Returns the new soft limit when it
/// changed. The hard limit is left alone.
pub fn raise() -> io::Result<Option<u64>> {
    let before = limits()?;
    let Some(want) = target(before.soft, before.hard, ceiling()) else {
        return Ok(None);
    };
    let new = libc::rlimit {
        rlim_cur: want,
        rlim_max: before.hard,
    };
    // SAFETY: `new` is a valid rlimit for this process's own limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The kernel may cap what it accepts (macOS): report the limit this process got.
    let after = limits()?.soft;
    Ok((after > before.soft).then_some(after))
}

/// The kernel's ceiling on a process's open files, where its hard limit reads as
/// infinite.
#[cfg(target_os = "macos")]
fn ceiling() -> Option<u64> {
    use std::ffi::CString;
    // launchd reports an infinite hard limit; the kernel caps the soft limit here and
    // rejects anything larger (hgl-ai#1146).
    let name = CString::new("kern.maxfilesperproc").ok()?;
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of_val(&value) as libc::size_t;
    // SAFETY: `name` is NUL-terminated; `value` and `len` are valid for the call.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut value as *mut libc::c_int as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && value > 0).then_some(value as u64).or_else(|| {
        // SAFETY: sysconf reads a fixed kernel value and is thread-safe.
        let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        (max > 0).then_some(max as u64)
    })
}

#[cfg(not(target_os = "macos"))]
fn ceiling() -> Option<u64> {
    // Linux accepts the hard limit itself, which its service managers already cap.
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Infinite on this platform: Linux and macOS spell RLIM_INFINITY differently.
    const INF: u64 = libc::RLIM_INFINITY;

    #[test]
    fn raises_a_soft_limit_below_the_hard_one() {
        assert_eq!(target(1024, 524_288, None), Some(524_288));
        assert_eq!(target(0, 1024, None), Some(1024));
        // A soft limit already at the hard one is left alone, and never lowered.
        assert_eq!(target(524_288, 524_288, None), None);
        assert_eq!(target(600_000, 524_288, None), None);
    }

    #[test]
    fn clamps_an_infinite_hard_limit_to_the_platform_ceiling() {
        // macOS reports infinity but refuses a soft limit above kern.maxfilesperproc.
        assert_eq!(target(256, INF, Some(245_760)), Some(245_760));
        assert_eq!(target(245_760, INF, Some(245_760)), None);
        // A finite hard limit stands even where the ceiling is higher.
        assert_eq!(target(256, 10_240, Some(245_760)), Some(10_240));
        assert_eq!(target(256, 10_240, None), Some(10_240));
    }

    /// This process's own limit: the release build's integration step.
    #[cfg(feature = "integration")]
    mod integration {
        use super::*;

        #[test]
        fn raise_reaches_the_hard_limit_and_is_idempotent() {
            let before = limits().expect("this process has an RLIMIT_NOFILE");
            let raised = raise().expect("raising RLIMIT_NOFILE");
            let after = limits().expect("this process has an RLIMIT_NOFILE");
            assert!(after.soft >= before.soft, "the soft limit never drops");
            assert_eq!(after.soft, raised.unwrap_or(before.soft));
            assert_eq!(raise().expect("the second raise"), None);
        }
    }
}
