/// The cases behind the integration feature: the release build's integration step.
#[cfg(feature = "integration")]
mod integration {
    use super::*;

    #[test]
    fn missing_profile_files_never_prove_an_empty_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let marker = root.join("step.lock");
        let control = root.join("step.json");
        assert!(StepTree::new(&marker, &control).is_err());
        std::fs::write(&marker, []).unwrap();
        std::fs::write(&control, []).unwrap();
        let tree = StepTree::new(&marker, &control).unwrap();
        // The supervisor sees both files and must never match its own step.
        let pid = std::process::id();
        assert!(user_pids().unwrap().contains(&pid));
        assert!(allows(pid, &tree.marker).unwrap());
        assert!(allows(pid, &tree.control).unwrap());
        assert!(!tree.contains(pid).unwrap());
        for path in [&marker, &control] {
            std::fs::remove_file(path).unwrap();
            assert!(!tree.sample(0).complete());
            assert!(tree.recover(None).is_err());
            std::fs::write(path, []).unwrap();
        }
    }

    fn child_with_missing_marker(
        cmd: &std::process::Command,
    ) -> (tempfile::TempDir, crate::CapChild) {
        use crate::{CapCommand, CapSpec};
        use std::process::Stdio;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let marker = root.join("step.lock");
        let control = root.join("step.json");
        std::fs::write(&marker, []).unwrap();
        std::fs::write(&control, []).unwrap();
        let tree = StepTree::new(&marker, &control).unwrap();
        std::fs::remove_file(&marker).unwrap();
        let mut child = CapCommand::new(CapSpec::new(1 << 30).with_address_limit(false), cmd)
            .container_session()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.track_step(tree);
        (dir, child)
    }

    #[test]
    fn forwarded_int_and_hup_do_not_add_term_during_grace() {
        use std::io::{BufRead, BufReader};
        use std::sync::atomic::AtomicU32;

        for sig in [libc::SIGINT, libc::SIGHUP] {
            let (_dir, mut child) = child_with_missing_marker(
                std::process::Command::new("sh")
                    .args(["-c", "trap '' INT HUP; echo ready; exec cat"]),
            );
            let mut ready = String::new();
            BufReader::new(child.take_stdout().unwrap())
                .read_line(&mut ready)
                .unwrap();
            assert_eq!(ready, "ready\n");
            let mut stdin = child.take_stdin();
            let mut first = true;
            let (out, _) = child
                .supervise_profile(
                    Some(&AtomicU32::new(1 << sig)),
                    |_| false,
                    |_, _| {
                        // Release the reader on the sweep after signal delivery.
                        if !std::mem::take(&mut first) {
                            drop(stdin.take());
                        }
                        Sample::new()
                    },
                    || NO_LIMIT,
                    None,
                    || true,
                )
                .unwrap();
            assert!(out.forwarded && out.stopped && !out.killed);
            assert_eq!(out.command_status, 0);
        }
    }

    #[test]
    fn the_grace_sends_term_once() {
        use std::io::{BufRead, BufReader};
        use std::sync::atomic::AtomicU32;

        // Bash (dash leaves `read` at a signal) counts its TERMs and reports them as its status. The time
        // limit's TERM and a forwarded one are each followed by five more sweeps.
        for forwarded in [false, true] {
            let (_dir, mut child) =
                child_with_missing_marker(std::process::Command::new("bash").args([
                    "-c",
                    r#"n=0; trap 'n=$((n+1))' TERM; echo ready
                    while :; do read -r x && break; [ $? -gt 128 ] || break; done
                    exit $n"#,
                ]));
            let mut ready = String::new();
            BufReader::new(child.take_stdout().unwrap())
                .read_line(&mut ready)
                .unwrap();
            assert_eq!(ready, "ready\n");
            let mut stdin = child.take_stdin();
            let mut sweeps = 0;
            let signals = AtomicU32::new(if forwarded { 1 << libc::SIGTERM } else { 0 });
            let (out, _) = child
                .supervise_profile(
                    Some(&signals),
                    |_| !forwarded,
                    |_, _| {
                        sweeps += 1;
                        if sweeps == 6 {
                            drop(stdin.take());
                        }
                        Sample::new()
                    },
                    || NO_LIMIT,
                    None,
                    || true,
                )
                .unwrap();
            assert_eq!((out.time_limit, out.forwarded), (!forwarded, forwarded));
            assert!(!out.killed, "{out:?}");
            assert_eq!(out.command_status, 1, "{out:?}");
        }
    }

    #[test]
    fn cleanup_gaps_preserve_established_memory_and_time_limits() {
        for timeout in [false, true] {
            let (_dir, mut child) = child_with_missing_marker(&std::process::Command::new("cat"));
            child.exit_limit = Duration::ZERO;
            let mut first = true;
            let paused = std::cell::Cell::new(false);
            let mut removals = 0;
            let (out, _) = child
                .supervise_profile(
                    None,
                    |_| timeout,
                    |tree, pid| {
                        if std::mem::take(&mut first) {
                            Sample {
                                rss: if timeout { 1 } else { 2 << 30 },
                                ..Sample::new()
                            }
                        } else if paused.get() {
                            Sample::new()
                        } else {
                            tree.sample(pid)
                        }
                    },
                    || NO_LIMIT,
                    Some(&mut |_| paused.set(true)),
                    || {
                        removals += 1;
                        removals == 2
                    },
                )
                .unwrap();
            assert!(paused.get());
            assert_eq!(removals, 2);
            assert_eq!(out.memory_limit, !timeout);
            assert_eq!(out.time_limit, timeout);
            assert_ne!(out.status, 0);
        }
    }

    #[test]
    fn lost_marker_keeps_the_waiter_until_reap_and_successful_retirement() {
        let (_dir, child) = child_with_missing_marker(&std::process::Command::new("cat"));
        let leader = child.id();
        let paused = std::cell::Cell::new(false);
        let mut attempts = 0;
        let error = child
            .supervise_profile(
                None,
                |_| false,
                |tree, pid| {
                    // Script the complete census after recovery, independent of
                    // other same-UID processes forking on the test machine.
                    if paused.get() {
                        Sample::new()
                    } else {
                        tree.sample(pid)
                    }
                },
                // The time without a complete count is over at the first one.
                || CensusFigures {
                    limit: Some(Duration::ZERO),
                    ..NO_LIMIT
                },
                Some(&mut |gap| {
                    assert_eq!(gap.sweep_error(), Some(io::ErrorKind::NotFound));
                    assert!(!crate::exited_unreaped(leader).unwrap());
                    paused.set(true);
                }),
                || {
                    assert!(paused.get());
                    assert_eq!(
                        crate::exited_unreaped(leader).unwrap_err().raw_os_error(),
                        Some(libc::ECHILD)
                    );
                    attempts += 1;
                    attempts == 2
                },
            )
            .unwrap_err();
        assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
        assert_eq!(attempts, 2);
    }

    /// As the `cap` command runs it, with nobody to tell of a lost census: the first
    /// count is incomplete and past the limit, the later ones are complete.
    fn lost_at_once(rss: u64, timeout: bool) -> io::Result<crate::CapOutcome> {
        let (_dir, child) = child_with_missing_marker(&std::process::Command::new("cat"));
        let mut first = true;
        child
            .supervise_profile(
                None,
                |_| timeout,
                |_, _| {
                    if std::mem::take(&mut first) {
                        Sample {
                            rss,
                            ..gap(Gap::NewProcess)
                        }
                    } else {
                        Sample::new()
                    }
                },
                || CensusFigures {
                    limit: Some(Duration::ZERO),
                    ..NO_LIMIT
                },
                None,
                || true,
            )
            .map(|(out, _)| out)
    }

    #[test]
    fn a_limit_found_by_the_count_that_loses_the_census_is_the_result() {
        for timeout in [false, true] {
            let out = lost_at_once(if timeout { 1 } else { 2 << 30 }, timeout).unwrap();
            assert_eq!((out.memory_limit, out.time_limit), (!timeout, timeout));
            assert_ne!(out.status, 0);
        }
        let error = lost_at_once(1, false).unwrap_err();
        assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
    }

    /// A leader that has exited with 0 and is not reaped.
    fn exited_child() -> (tempfile::TempDir, crate::CapChild) {
        let (dir, mut child) = child_with_missing_marker(&std::process::Command::new("cat"));
        drop(child.take_stdin());
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: waitid writes only to `info`; WNOWAIT leaves the child to reap.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(rc, 0);
        (dir, child)
    }

    #[test]
    fn a_finished_step_outlasts_more_than_eight_incomplete_counts() {
        let (_dir, child) = exited_child();
        let churn = MAX_INCOMPLETE + 4;
        let counts = std::cell::Cell::new(0);
        let mut lost = false;
        let (out, _) = child
            .supervise_profile(
                None,
                |_| false,
                |_, _| {
                    counts.set(counts.get() + 1);
                    if counts.get() > churn {
                        Sample::new()
                    } else {
                        gap(Gap::Unpinned)
                    }
                },
                || NO_LIMIT,
                Some(&mut |_| lost = true),
                || {
                    // Only the complete, empty count releases the reservation.
                    assert_eq!(counts.get(), churn + 1);
                    true
                },
            )
            .unwrap();
        assert_eq!(out.status, 0);
        assert!(!out.limit_reached() && !out.stopped && !out.killed && !lost);
    }

    /// As the builder waits: a loss pauses admission, and supervision goes on.
    #[test]
    fn a_finished_step_lost_after_its_exit_keeps_its_reservation_until_proved_empty() {
        let (_dir, mut child) = exited_child();
        child.exit_limit = Duration::ZERO;
        let churn = 2 * MAX_INCOMPLETE + 2;
        let counts = std::cell::Cell::new(0);
        let mut paused_at = Vec::new();
        let mut retired = 0;
        let error = child
            .supervise_profile(
                None,
                |_| false,
                |_, _| {
                    counts.set(counts.get() + 1);
                    if counts.get() > churn {
                        Sample::new()
                    } else {
                        gap(Gap::Unpinned)
                    }
                },
                || NO_LIMIT,
                Some(&mut |_| paused_at.push(counts.get())),
                || {
                    // Neither the loss nor the gaps after it release the reservation.
                    assert_eq!(counts.get(), churn + 1);
                    retired += 1;
                    true
                },
            )
            .unwrap_err();
        assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
        // The first loss pauses admission, and eight more gaps repeat the pause.
        assert_eq!(paused_at, [MAX_INCOMPLETE, 2 * MAX_INCOMPLETE]);
        assert_eq!(retired, 1);
    }

    /// As the `cap` command waits, which has no reservation: the loss is its result.
    #[test]
    fn the_cap_command_refuses_a_finished_step_that_is_never_proved_empty() {
        let (_dir, mut child) = exited_child();
        child.exit_limit = Duration::ZERO;
        let error = child
            .supervise_profile(
                None,
                |_| false,
                |_, _| gap(Gap::Unpinned),
                || NO_LIMIT,
                None,
                || panic!("retired without a complete, empty count"),
            )
            .unwrap_err();
        assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
    }

    #[test]
    fn a_limit_first_seen_after_the_exit_does_not_replace_the_lost_census() {
        let (_dir, mut child) = exited_child();
        child.exit_limit = Duration::ZERO;
        let mut counts = 0;
        let error = child
            .supervise_profile(
                None,
                |_| false,
                |_, _| {
                    counts += 1;
                    if counts > MAX_INCOMPLETE {
                        return Sample::new();
                    }
                    Sample {
                        // Only the last strict count sees the worker over the cap.
                        rss: if counts == MAX_INCOMPLETE { 2 << 30 } else { 1 },
                        ..gap(Gap::NewProcess)
                    }
                },
                || NO_LIMIT,
                None,
                || true,
            )
            .unwrap_err();
        assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
        assert_eq!(counts, MAX_INCOMPLETE);
    }

    /// A tree that forks and exits at every count, over a real leader. `rss` is what
    /// each incomplete count still sees, and the leader's input closes after `counts`.
    fn churn(
        rss: u64,
        counts: usize,
        limit: impl Fn(usize) -> Option<Duration>,
    ) -> (io::Result<crate::CapOutcome>, usize, bool) {
        let (_dir, mut child) = child_with_missing_marker(&std::process::Command::new("cat"));
        let mut input = child.take_stdin();
        let leader = child.id();
        let seen = std::cell::Cell::new(0);
        let ended = std::cell::Cell::new(0);
        let mut lost = false;
        let result = child.supervise_profile(
            None,
            |_| false,
            |_, _| {
                seen.set(seen.get() + 1);
                if seen.get() == counts {
                    input.take();
                }
                if crate::exited_unreaped(leader).unwrap() {
                    // Four incomplete counts of the tree that is left, then a complete one.
                    ended.set(ended.get() + 1);
                    if ended.get() > 4 {
                        return Sample::new();
                    }
                }
                Sample {
                    rss,
                    ..gap(Gap::NewProcess)
                }
            },
            || CensusFigures {
                limit: limit(seen.get()),
                ..NO_LIMIT
            },
            Some(&mut |_| lost = true),
            || {
                // Only a complete, empty count releases the reservation.
                assert_eq!(ended.get(), 5);
                true
            },
        );
        (result.map(|(out, _)| out), seen.get(), lost)
    }

    #[test]
    fn a_tree_that_always_churns_passes_after_more_than_eight_incomplete_counts() {
        let counts = MAX_INCOMPLETE + 2;
        let (out, seen, lost) = churn(1, counts, |_| Some(Duration::from_secs(3600)));
        let out = out.unwrap();
        assert_eq!(out.status, 0);
        assert!(!out.limit_reached() && !out.stopped && !lost);
        assert!(seen > counts);
    }

    #[test]
    fn a_tree_that_always_churns_is_stopped_over_its_cap() {
        let (out, _, lost) = churn(2 << 30, usize::MAX, |_| None);
        let out = out.unwrap();
        assert!(out.memory_limit && !lost);
        assert_ne!(out.status, 0);
    }

    #[test]
    fn no_complete_count_for_the_limit_stops_the_step() {
        // The limit is read again at each count, so a change reaches a running step.
        let changed = MAX_INCOMPLETE + 2;
        let (out, seen, lost) = churn(1, usize::MAX, |seen| {
            (seen >= changed).then_some(Duration::ZERO)
        });
        let error = out.unwrap_err();
        assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
        assert!(lost && seen > changed);
    }
}
