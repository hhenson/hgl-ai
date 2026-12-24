//! Signal the members of a run until a process list shows that none is left.
//!
//! A failed list is inconclusive: it sends no signal and does not count as empty. It is
//! read again while the time lasts, and then its error is the result.

use std::io;
use std::time::{Duration, Instant};

/// The clock and the wait between two lists.
pub(crate) trait Pace {
    fn elapsed(&self) -> Duration;
    fn pause(&self);
}

/// The system clock, with [`crate::POLL`] between two lists.
pub(crate) struct Polling(Instant);

impl Polling {
    pub(crate) fn start() -> Self {
        Self(Instant::now())
    }
}

impl Pace for Polling {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }

    fn pause(&self) {
        std::thread::sleep(crate::POLL);
    }
}

/// TERM to the members, KILL to those still there after `grace`. Whether KILL was sent.
/// `Ok` after a KILL can leave a member that outlasted [`crate::SHELL_GRACE`].
pub(crate) fn term_then_kill<P>(
    mut members: impl FnMut() -> io::Result<Vec<P>>,
    mut signal: impl FnMut(&P, libc::c_int),
    grace: Duration,
    pace: &impl Pace,
) -> io::Result<bool> {
    let since = pace.elapsed();
    let first = loop {
        match members() {
            Ok(first) => break first,
            Err(e) if pace.elapsed().saturating_sub(since) >= crate::SHELL_GRACE => return Err(e),
            Err(_) => pace.pause(),
        }
    };
    if first.is_empty() {
        return Ok(false);
    }
    for p in &first {
        signal(p, libc::SIGTERM);
    }
    let since = pace.elapsed();
    while pace.elapsed().saturating_sub(since) < grace && !members().is_ok_and(|m| m.is_empty()) {
        pace.pause();
    }
    kill(members, signal, pace)
}

/// KILL to the members until none is left, for at most [`crate::SHELL_GRACE`]. Whether
/// any was sent.
pub(crate) fn kill<P>(
    mut members: impl FnMut() -> io::Result<Vec<P>>,
    mut signal: impl FnMut(&P, libc::c_int),
    pace: &impl Pace,
) -> io::Result<bool> {
    let since = pace.elapsed();
    let mut killed = false;
    loop {
        let left = members();
        let over = pace.elapsed().saturating_sub(since) >= crate::SHELL_GRACE;
        match left {
            Ok(left) if left.is_empty() || over => return Ok(killed),
            Ok(left) => {
                killed = true;
                for p in &left {
                    signal(p, libc::SIGKILL);
                }
            }
            Err(e) if over => return Err(e),
            Err(_) => {}
        }
        pace.pause();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Time passes only between two lists.
    #[derive(Default)]
    struct Steps(Cell<Duration>);

    impl Pace for Steps {
        fn elapsed(&self) -> Duration {
            self.0.get()
        }

        fn pause(&self) {
            self.0.set(self.0.get() + crate::POLL);
        }
    }

    const FAILED: Option<&[u32]> = None;
    const LIVE: Option<&[u32]> = Some(&[7]);
    const ABSENT: Option<&[u32]> = Some(&[]);

    /// The result, the signals sent and the number of lists read. The last list of the
    /// script repeats.
    fn run(
        script: &[Option<&[u32]>],
        grace: Duration,
    ) -> (io::Result<bool>, Vec<(u32, i32)>, usize) {
        let mut sent = Vec::new();
        let mut lists = 0;
        let result = term_then_kill(
            || {
                let list = script[lists.min(script.len() - 1)];
                lists += 1;
                list.map(<[u32]>::to_vec)
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))
            },
            |p, sig| sent.push((*p, sig)),
            grace,
            &Steps::default(),
        );
        (result, sent, lists)
    }

    const TERM: (u32, i32) = (7, libc::SIGTERM);
    const KILL: (u32, i32) = (7, libc::SIGKILL);

    #[test]
    fn a_list_that_always_fails_is_an_error_and_sends_no_signal() {
        let (result, sent, lists) = run(&[FAILED], crate::POLL);
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::ENOMEM));
        assert!(sent.is_empty());
        assert!(lists > 1, "a failed list is read again");
    }

    #[test]
    fn a_proven_absence_needs_no_signal() {
        for script in [&[ABSENT][..], &[FAILED, ABSENT]] {
            let (result, sent, lists) = run(script, crate::POLL);
            assert!(!result.unwrap());
            assert!(sent.is_empty());
            assert_eq!(lists, script.len());
        }
    }

    #[test]
    fn a_live_member_is_found_after_a_failed_list() {
        let (result, sent, _) = run(&[FAILED, LIVE, ABSENT], crate::POLL);
        assert!(!result.unwrap());
        assert_eq!(sent, [TERM]);
    }

    #[test]
    fn a_failed_list_does_not_end_the_grace_or_the_kill() {
        // The member outlasts a grace of two lists, the first of which fails. The next
        // failed list sends nothing and does not end the KILLs either.
        let script = [LIVE, FAILED, LIVE, FAILED, LIVE, ABSENT];
        let (result, sent, lists) = run(&script, 2 * crate::POLL);
        assert!(result.unwrap());
        assert_eq!(sent, [TERM, KILL]);
        assert_eq!(lists, script.len());
    }

    #[test]
    fn a_member_last_seen_alive_is_not_reported_gone() {
        let (result, sent, _) = run(&[LIVE, FAILED], crate::POLL);
        assert!(result.is_err());
        assert_eq!(sent, [TERM]);
        let (result, sent, _) = run(&[LIVE, LIVE, FAILED], Duration::ZERO);
        assert!(result.is_err());
        assert_eq!(sent, [TERM, KILL]);
    }
}
