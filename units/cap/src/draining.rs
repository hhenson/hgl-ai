//! Signal the members of a run until a process list shows that none is left.
//!
//! A failed list is inconclusive: it sends no signal and does not count as empty. It is
//! read again while the time lasts, and then its error is the result. Only an empty list
//! shows that the members are gone: one that outlasts KILL is an error too.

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

/// The lists of a run whose members are known by an id that the system can give to others
/// once no member is left, such as a session's. `list` takes whether every process with
/// the id is the run's; `ours` says so for the first list. After a failed list the id can
/// have passed to others, so the next list counts only if `held` then finds the leader or
/// a member of the last good list still there: the id was the run's for the whole of it.
/// Otherwise it is an error. An empty list needs no such proof: nobody has the id.
pub(crate) fn while_held<P, W>(
    ours: bool,
    mut list: impl FnMut(bool) -> io::Result<Vec<P>>,
    witness: impl Fn(&P) -> Option<W>,
    mut held: impl FnMut(&[W]) -> bool,
) -> impl FnMut() -> io::Result<Vec<P>> {
    let mut last = Vec::new();
    let mut failed = false;
    move || {
        let unsure = ours && failed;
        failed = true;
        let members = list(ours)?;
        // Only now, with the members pinned: before the list it would prove nothing of them.
        if unsure && !members.is_empty() && !held(&last) {
            return Err(io::Error::other(
                "the process list failed, and the run's id may now be another's",
            ));
        }
        failed = false;
        last = members.iter().filter_map(&witness).collect();
        Ok(members)
    }
}

/// TERM to the members, KILL to those still there after `grace`. Whether KILL was sent.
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
            Err(e) if pace.elapsed().saturating_sub(since) >= crate::REPORT_GRACE => return Err(e),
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
    while pace.elapsed().saturating_sub(since) < grace {
        // The run is gone, and its id with it: another list could find the id's next holder.
        if members().is_ok_and(|m| m.is_empty()) {
            return Ok(false);
        }
        pace.pause();
    }
    kill(members, signal, pace)
}

/// KILL to the members until none is left. Whether any was sent. The first list that
/// succeeds may take [`crate::REPORT_GRACE`], and so may the members after the first KILL.
pub(crate) fn kill<P>(
    mut members: impl FnMut() -> io::Result<Vec<P>>,
    mut signal: impl FnMut(&P, libc::c_int),
    pace: &impl Pace,
) -> io::Result<bool> {
    let mut since = pace.elapsed();
    let mut killed = false;
    loop {
        let left = members();
        let over = pace.elapsed().saturating_sub(since) >= crate::REPORT_GRACE;
        match left {
            Ok(left) if left.is_empty() => return Ok(killed),
            Ok(_) if over && killed => {
                return Err(io::Error::other("a process is still there after KILL"));
            }
            Ok(left) => {
                if !killed {
                    killed = true;
                    since = pace.elapsed();
                }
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

    #[test]
    fn a_member_first_listed_when_the_time_is_over_is_killed_and_must_go() {
        let failures = crate::REPORT_GRACE.as_millis() / crate::POLL.as_millis();
        let mut script = vec![LIVE];
        script.extend((0..failures).map(|_| FAILED));
        script.push(LIVE);
        // It never goes.
        let (result, sent, _) = run(&script, Duration::ZERO);
        assert!(result.is_err());
        assert_eq!(sent[..2], [TERM, KILL]);
        // It goes at the KILL.
        script.push(ABSENT);
        let (result, sent, _) = run(&script, Duration::ZERO);
        assert!(result.unwrap());
        assert_eq!(sent, [TERM, KILL]);
    }

    /// The lists that [`while_held`] lets through. `held` answers in turn whether the id
    /// is still the run's.
    fn guarded(ours: bool, script: &[Option<&[u32]>], held: &[bool]) -> Vec<Option<Vec<u32>>> {
        let mut lists = script.iter();
        let mut held = held.iter();
        let mut next = while_held(
            ours,
            |mine| {
                assert_eq!(mine, ours);
                lists
                    .next()
                    .unwrap()
                    .map(<[u32]>::to_vec)
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))
            },
            |p| Some(*p),
            |_| *held.next().unwrap(),
        );
        script.iter().map(|_| next().ok()).collect()
    }

    #[test]
    fn an_id_that_may_be_reused_after_a_failed_list_reaches_no_process() {
        let live = Some(vec![7]);
        assert_eq!(
            guarded(true, &[FAILED, LIVE, LIVE], &[false; 2]),
            [None, None, None]
        );
        assert_eq!(
            guarded(true, &[FAILED, LIVE, LIVE], &[true]),
            [None, live.clone(), live.clone()]
        );
        assert_eq!(
            guarded(true, &[LIVE, FAILED, LIVE], &[false]),
            [live.clone(), None, None]
        );
        // Nobody has the id: the run is gone, whoever led it.
        assert_eq!(
            guarded(true, &[LIVE, FAILED, ABSENT], &[]),
            [live.clone(), None, Some(vec![])]
        );
        // Without the id as proof, each process proves itself.
        assert_eq!(guarded(false, &[FAILED, LIVE], &[]), [None, live]);
    }

    #[test]
    fn an_id_reused_after_the_run_was_seen_gone_reaches_no_process() {
        // The run goes in the grace, behind a failed list; then the id is another's.
        let mut lists = [LIVE, FAILED, ABSENT, LIVE].into_iter();
        let mut sent = Vec::new();
        let result = term_then_kill(
            while_held(
                true,
                |_| {
                    let list = lists.next().unwrap();
                    list.map(<[u32]>::to_vec)
                        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))
                },
                |p| Some(*p),
                |_| false,
            ),
            |p, sig| sent.push((*p, sig)),
            2 * crate::POLL,
            &Steps::default(),
        );
        assert!(!result.unwrap());
        assert_eq!(sent, [TERM]);
        assert_eq!(lists.len(), 1, "the list after the empty one is not read");
    }

    #[test]
    fn an_id_reused_while_the_list_is_read_reaches_no_process() {
        // The last witness is there when the list begins and gone when it ends.
        let there = Cell::new(true);
        let mut lists = [FAILED, LIVE].into_iter();
        let mut next = while_held(
            true,
            |_| {
                let list = lists.next().unwrap();
                there.set(list.is_none());
                list.map(<[u32]>::to_vec)
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))
            },
            |p| Some(*p),
            |_| there.get(),
        );
        assert!(next().is_err());
        assert!(next().is_err(), "the replacement was taken for the run");
    }

    #[test]
    fn the_members_of_the_last_list_vouch_for_the_id() {
        let mut lists = [LIVE, FAILED, LIVE].into_iter();
        let mut next = while_held(
            true,
            |_| {
                let list = lists.next().unwrap();
                list.map(<[u32]>::to_vec)
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))
            },
            |p| Some(*p),
            |last| last == [7],
        );
        assert!(next().is_ok());
        assert!(next().is_err());
        assert_eq!(next().unwrap(), [7]);
    }
}
