/// The cases behind the integration feature: the release build's integration step.
#[cfg(feature = "integration")]
mod integration {
    use super::*;

    // Exercise the scope reporter even when the test host has no user bus.
    #[cfg(target_os = "linux")]
    #[test]
    fn scope_keeps_child_stderr_without_shell_signal_diagnostics() {
        for (script, code, signal) in [
            ("kill -TERM $$", STATUS_TERM, None),
            ("kill -KILL $$", STATUS_KILL, Some(libc::SIGKILL)),
            ("exit 137", STATUS_KILL, None),
        ] {
            let report = tempfile::NamedTempFile::new().unwrap();
            let out = Command::new(crate::support::binary())
                .args([INNER, "/bin/sh", "-c"])
                .arg(format!("echo child >&2; {script}"))
                .env(REPORT_ENV, report.path())
                .output()
                .unwrap();
            assert_eq!(status_code(out.status), code);
            assert_eq!(out.status.signal(), signal);
            assert_eq!(out.stderr, b"child\n");
            let text = std::fs::read_to_string(report.path()).unwrap();
            assert!(text.starts_with(&format!("started\nrc {code}\n")), "{text}");
        }
    }

    /// Also inside a confined macOS step: this needs no profile of its own.
    #[test]
    fn a_group_is_drained_without_a_process_list() {
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        let guard = Duration::from_secs(60);
        for (script, grace, killed) in [
            ("exit 7", guard, false),
            ("exec 3<&0; /bin/cat <&3 & exit 7", guard, false),
            (
                "trap '' TERM; exec 3<&0; /bin/cat <&3 & exit 7",
                Duration::ZERO,
                true,
            ),
        ] {
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            // Only a signal ends the worker: its input stays open.
            let input = child.stdin.take();
            let mut output = child.stdout.take().unwrap();
            assert_eq!(drain_group(&mut child, grace).unwrap(), killed, "{script}");
            // The worker held it open.
            assert_eq!(output.read_to_end(&mut Vec::new()).unwrap(), 0);
            assert_eq!(child.wait().unwrap().code(), Some(7), "{script}");
            drop(input);
        }
    }

    #[test]
    fn a_helper_whose_time_is_over_is_killed_and_reaped() {
        // Only a signal ends it: its input stays open.
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let input = child.stdin.take();
        assert!(!succeeds(&mut child, || true));
        // Its status was collected: the kernel has no such child any more.
        let pid = child.id() as libc::pid_t;
        // SAFETY: no status is asked for.
        let left = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(left, -1);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        drop(input);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_scope_does_not_run_a_command_whose_start_it_cannot_record() {
        let dir = tempfile::tempdir().unwrap();
        for report in [Path::new("/dev/full"), &dir.path().join("none/report")] {
            let out = Command::new(crate::support::binary())
                .args(["cap", INNER, "/bin/echo", "ran"])
                .env(REPORT_ENV, report)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(125), "{report:?}");
            assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
        }
    }

    /// Runs in a process of its own ([`adopted_orphans_are_reaped`]): the supervisor
    /// reaps every child of its process. The time limit's clock is read once a pass,
    /// after the reaping, so it paces the test without a wait of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn reaping_helper() {
        use std::io::BufRead;
        if std::env::var_os("CAP_REAPING_HELPER").is_none() {
            return;
        }
        // SAFETY: this process runs this test only.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        // Each substitution ends before its pid is printed, so this process has
        // adopted the daemon by then. The second is left for the final drain. `read`
        // holds the command until its input closes.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"for i in 1 2; do
                pid=$(setsid tail -f /dev/null >/dev/null 2>&1 & echo $!)
                echo "$pid"
            done
            read -r line
            exit 7"#,
        ]);
        let mut child = CapCommand::new(CapSpec::new(512 << 20), &cmd)
            .method(Method::Rlimit)
            .container_session()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.subreaper = true;
        let mut input = child.take_stdin();
        let mut lines = std::io::BufReader::new(child.take_stdout().unwrap()).lines();
        let mut daemons = Vec::new();
        let mut pass = 0;
        let mut reaped = false;
        let outcome = child
            .supervise(None, |_| {
                pass += 1;
                if pass == 1 {
                    daemons.extend((0..2).map(|_| lines.next().unwrap().unwrap()));
                    let pid = daemons[0].parse().unwrap();
                    send(pid, libc::SIGKILL);
                    // SAFETY: a zeroed siginfo_t is valid. This returns once the
                    // adopted daemon has exited, and leaves it unreaped.
                    unsafe {
                        let mut info: libc::siginfo_t = std::mem::zeroed();
                        let flags = libc::WEXITED | libc::WNOWAIT;
                        assert_eq!(libc::waitid(libc::P_PID, pid, &mut info, flags), 0);
                    }
                } else if input.is_some() {
                    reaped = procs::get(daemons[0].parse().unwrap()).is_none();
                    drop(input.take());
                }
                false
            })
            .unwrap();
        assert_eq!(outcome.status, 7, "{outcome:?}");
        assert!(reaped, "the killed daemon was left while the command ran");
        // SAFETY: a null status is allowed.
        let left = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        let error = io::Error::last_os_error().raw_os_error();
        assert_eq!((left, error), (-1, Some(libc::ECHILD)), "a child is left");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn adopted_orphans_are_reaped() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::integration::reaping_helper",
                "--nocapture",
            ])
            .env("CAP_REAPING_HELPER", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }

    #[test]
    fn term_grace_starts_after_signal_delivery() {
        let start = Instant::now();
        let clock = std::cell::Cell::new(start);
        let grace = Duration::from_secs(1);
        let phase = term_phase(|| clock.set(start + grace), || clock.get());
        let Phase::Term(since) = phase else {
            panic!("expected TERM phase");
        };
        // A delayed signal operation must not consume any of the grace period.
        assert!(clock.get().duration_since(since) < grace);
        assert_eq!(since, start + grace);
    }

    #[test]
    fn this_process_is_measured() {
        let (members, rss) = tree_rss(std::process::id(), Membership::default()).unwrap();
        assert!(members.contains(&std::process::id()));
        assert!(rss > 0);
        let me = std::process::id();
        let ppid = std::os::unix::process::parent_id();
        let table = process_table().unwrap();
        assert_eq!(table.get(&me).map(|e| e.0), Some(ppid));
    }
}
