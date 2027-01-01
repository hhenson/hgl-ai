/// Real child processes and the live process table: the path-gated tier (hgl-ai#305),
/// `--features integration`.
#[cfg(all(test, feature = "integration"))]
mod integration {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    /// `/bin/sh -c SCRIPT ARGS...`, the arguments as `$0`, `$1`, ...
    const SCRIPT: &str = "echo ready; read x";
    const ARGS: [&str; 2] = ["hgl ai (probe)", ""];

    #[test]
    fn this_process_and_its_parent_are_listed() {
        let me = std::process::id();
        let ppid = std::os::unix::process::parent_id();
        let all = list().unwrap();
        let mine = all.iter().find(|p| p.pid == me).expect("listed");
        assert_eq!(mine.ppid, ppid);
        // SAFETY: getpgrp has no preconditions.
        assert_eq!(i64::from(mine.pgid), i64::from(unsafe { libc::getpgrp() }));
        assert!(!mine.zombie);
        // Linux documents the `/proc/<pid>/stat` RSS as inaccurate: a thread's recent page
        // faults are not counted in it until they are folded in, so it can read 0 for a
        // live process (hgl-ai#1414). Its parsing is checked on a fixed line in `tests`.
        #[cfg(target_os = "macos")]
        assert!(mine.rss > 0);
        assert_eq!(get(me).map(|p| p.ppid), Some(ppid));
        let id = Process::open(me).unwrap().identity().unwrap();
        assert_eq!(
            id.exe.file_name(),
            std::env::current_exe().unwrap().file_name()
        );
        assert_eq!(id.args, std::env::args_os().collect::<Vec<_>>());
        let me = Process::open(me).unwrap();
        // SAFETY: getsid(0) has no preconditions.
        assert_eq!(
            i64::from(me.session().unwrap()),
            i64::from(unsafe { libc::getsid(0) })
        );
    }

    #[test]
    fn no_such_pid() {
        // Above any pid the kernels hand out.
        assert_eq!(get(i32::MAX as u32), None);
        assert_eq!(get(u32::MAX), None);
        for pid in [0, 1, i32::MAX as u32, u32::MAX] {
            assert!(Process::open(pid).is_err(), "{pid}");
        }
    }

    /// A shell that has printed `ready` and waits on its stdin. The line proves the shell
    /// executed its first command, so its argument list is populated. It does not guarantee
    /// a nonzero RSS in `/proc/<pid>/stat`, whose value Linux documents as inaccurate.
    fn ready_child() -> std::process::Child {
        use std::io::BufRead as _;
        use std::process::Stdio;
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(SCRIPT)
            .args(ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        child
    }

    /// Leave `pid` a zombie: exited, not reaped.
    fn exit_unreaped(pid: u32) {
        // SAFETY: kill only sends a signal; a zeroed siginfo_t is valid and waitid only
        // writes it, and WNOWAIT leaves the child to be reaped later.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT);
        }
    }

    #[test]
    fn a_child_is_seen_with_its_group_then_as_a_zombie_then_not_at_all() {
        let mut child = ready_child();
        let pid = child.id();
        let p = get(pid).expect("the child is visible");
        assert_eq!((p.ppid, p.pgid, p.zombie), (std::process::id(), pid, false));
        assert!(list().unwrap().iter().any(|q| q.pid == pid));
        exit_unreaped(pid);
        let z = get(pid).expect("a zombie is listed");
        assert!(z.zombie && z.rss == 0, "{z:?}");
        child.wait().unwrap();
        assert_eq!(get(pid), None);
    }

    #[test]
    fn a_handle_reads_and_signals_its_own_process_only() {
        let mut child = ready_child();
        let pid = child.id();
        let h = Process::open(pid).unwrap();
        let id = h.identity().unwrap();
        // The shell binary, resolved (macOS's /bin/sh execs bash or dash; Linux's is a
        // link to dash or bash).
        let name = id
            .exe
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        assert!(
            id.exe.is_absolute() && id.exe.is_file() && ["sh", "bash", "dash"].contains(&name),
            "{id:?}"
        );
        // Spaces, parentheses and an empty argument survive.
        let mut want = vec!["-c", SCRIPT];
        want.extend(ARGS);
        assert_eq!(id.args[1..], want);
        h.signal(libc::SIGSTOP).unwrap();
        h.signal(libc::SIGCONT).unwrap();
        assert!(get(pid).is_some_and(|p| !p.zombie), "still running");
        // Gone: the handle reaches nothing, though `kill(pid)` would reach whatever
        // process gets the pid next.
        exit_unreaped(pid);
        child.wait().unwrap();
        let esrch = |e: io::Error| e.raw_os_error() == Some(libc::ESRCH);
        assert!(h.signal(libc::SIGHUP).is_err_and(esrch));
        assert!(h.identity().is_err());
        assert!(Process::open(pid).is_err());
    }

    /// The session and the environment as the child was started with them: what a
    /// recorded command's owner checks before it signals (docs/build.md BUILD-19).
    #[test]
    fn a_handle_reads_the_session_and_environment_of_its_process() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "echo ready; read x"])
            .env("HGL_AI_PROBE_NONCE", "n1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        let h = Process::open(child.id()).unwrap();
        // SAFETY: getsid(0) has no preconditions.
        assert_eq!(
            i64::from(h.session().unwrap()),
            i64::from(unsafe { libc::getsid(0) })
        );
        // macOS withholds another process's environment: there it is never carried.
        assert_eq!(
            h.carries("HGL_AI_PROBE_NONCE", "n1").unwrap(),
            cfg!(target_os = "linux")
        );
        assert!(!h.carries("HGL_AI_PROBE_NONCE", "n2").unwrap());
        // A whole entry only: not a prefix of the name, nor its value split elsewhere.
        assert!(!h.carries("HGL_AI_PROBE_NONC", "E=n1").unwrap());
        // Its start token is fixed for its life (with its pid, it names this process: two
        // processes started in one clock tick share a Linux start time).
        let token = h.start_token().unwrap();
        assert_eq!(h.start_token().unwrap(), token);
        exit_unreaped(child.id());
        child.wait().unwrap();
        assert!(h.carries("HGL_AI_PROBE_NONCE", "n1").is_err());
        assert!(h.session().is_err());
        assert!(h.start_token().is_err());
    }

    /// hgl-ai#778 r3 7180 F1: a recorded command's session is drained before its leader
    /// is reaped, however fast the leader exits: a command that exits at once, leaving a
    /// worker with a cleared environment in its session, never leaves the worker alive
    /// once `wait` returns.
    #[test]
    fn a_container_session_is_drained_before_its_leader_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..40 {
            let pidfile = dir.path().join(format!("worker.{i}"));
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.arg("-c").arg(format!(
                "exec 3<&0; /usr/bin/env -i /bin/cat <&3 >/dev/null 2>&1 & echo $! > '{}'; exit 0",
                pidfile.display()
            ));
            let spec =
                crate::CapSpec::new(1 << 30).with_kill_after(std::time::Duration::from_secs(1));
            let mut child = crate::CapCommand::new(spec, &cmd)
                .method(crate::Method::Rlimit)
                .container_session()
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let _input = child.take_stdin().unwrap();
            if i % 2 == 0 {
                #[cfg(target_os = "linux")]
                {
                    // An unavailable handle still leaves an owned, unreaped child.
                    child.session_leader = None;
                }
                child.wait().unwrap();
            } else {
                // SAFETY: waitid only writes the valid siginfo buffer. WNOWAIT
                // leaves the child reserved for the shared drain.
                let exited = unsafe {
                    let mut info: libc::siginfo_t = std::mem::zeroed();
                    libc::waitid(
                        libc::P_PID,
                        child.id(),
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                assert_eq!(exited, 0, "{}", io::Error::last_os_error());
                child
                    .drain_private_session(std::time::Duration::from_secs(1))
                    .expect("shared session cleanup is available")
                    .unwrap();
                child.child.wait().unwrap();
            }
            let pid: u32 = std::fs::read_to_string(&pidfile)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(
                get(pid).is_none_or(|p| p.zombie),
                "iteration {i}: the worker {pid} lives"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_probe_can_signal_both_waiting_shells_without_ending_them() {
        use std::io::Write as _;
        let mut shells = [ready_child(), ready_child()];
        let [leader, worker] = shells.each_ref().map(|p| p.id());
        let sample = macos::Sample {
            members: vec![
                Process::open(leader).unwrap(),
                Process::open(worker).unwrap(),
            ],
            rss: get(leader).unwrap().rss + get(worker).unwrap().rss,
            gap: None,
        };
        assert!(sample.verify_pair(leader, leader).is_err());
        sample.verify_pair(leader, worker).unwrap();
        for shell in &mut shells {
            shell.stdin.as_mut().unwrap().write_all(b"done\n").unwrap();
            assert!(shell.wait().unwrap().success());
        }
        assert!(sample.verify_pair(leader, worker).is_err());
    }
}
