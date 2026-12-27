#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;

    fn lock(dir: &tempfile::TempDir) -> RunLock {
        let env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        RunLock::new(&env, "host-a=demo=12").unwrap()
    }

    /// Whether this process runs `test` alone. If not, a child has now done so.
    ///
    /// What another test starts has a copy of each descriptor of this process until its
    /// exec. So where this process holds a lock, settling it would signal that test's child
    /// (hgl-ai#5173).
    fn alone(test: &str) -> bool {
        const ALONE: &str = "HGL_AI_TEST_ALONE";
        if std::env::var_os(ALONE).is_some_and(|v| v == test) {
            return true;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("run_lock::tests::{test}")])
            .env(ALONE, test)
            .output()
            .unwrap();
        // A name that matches no test passes too.
        let ran = String::from_utf8_lossy(&out.stdout).contains(" 1 passed;");
        assert!(out.status.success() && ran, "{test}: {out:?}");
        false
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_whose_holder_cannot_be_ended_is_in_use() {
        if !alone("a_lock_whose_holder_cannot_be_ended_is_in_use") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        // This process is never a member, so its other descriptor stands for a survivor.
        let held = runs.settle().await.unwrap();
        assert_eq!(runs.settle().await.err().unwrap().to_string(), "in-use");
        drop(held);
        runs.settle().await.unwrap();
    }

    #[test]
    fn a_signal_reaches_the_process_that_was_bound_or_none() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let bound = imp::bind(child.id() as i32).unwrap().unwrap();
        // It is ignored by default.
        assert!(bound.signal(libc::SIGWINCH));
        child.kill().unwrap();
        child.wait().unwrap();
        // The number is free for another one.
        assert!(!bound.signal(libc::SIGWINCH));
        #[cfg(target_os = "linux")]
        assert!(bound.gone());
    }

    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::process::{Child, ChildStdin, ChildStdout};

    struct Writer {
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        given: Given,
        holder: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
        pid: i32,
        #[cfg(target_os = "linux")]
        bound: imp::Bound,
    }

    impl Writer {
        async fn start(runs: &RunLock) -> Self {
            Self::start_as(runs, "cat").await
        }

        /// `cat` is the shell's words that become the writer.
        async fn start_as(runs: &RunLock, cat: &str) -> Self {
            let idle = runs.settle().await.unwrap();
            let fd = idle.0.as_raw_fd();
            // Give the background cat a pipe even in a non-interactive shell.
            let input = if fd == 9 { 8 } else { 9 };
            let child = format!("trap '' TERM; exec {fd}>&-; exec {cat}");
            let script = format!("exec {input}<&0; ({child}) <&{input} & echo $!; wait");
            let mut cmd = tokio::process::Command::new("bash");
            cmd.args(["-c", &script])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .process_group(0)
                .kill_on_drop(true);
            let given = idle.give(&mut cmd).unwrap();
            let mut holder = cmd.spawn().unwrap();
            drop(cmd);
            let input = holder.stdin.take().unwrap();
            let mut output = BufReader::new(holder.stdout.take().unwrap());
            let mut line = String::new();
            output.read_line(&mut line).await.unwrap();
            let pid = line.trim().parse().unwrap();
            let mut writer = Self {
                given,
                holder,
                input,
                output,
                pid,
                #[cfg(target_os = "linux")]
                bound: imp::bind(pid).unwrap().unwrap(),
            };
            // Only cat, after closing the lock and completing exec, can answer.
            writer.echo().await;
            writer
        }

        async fn echo(&mut self) {
            self.input.write_all(b"up\n").await.unwrap();
            let mut line = String::new();
            self.output.read_line(&mut line).await.unwrap();
            assert_eq!(line, "up\n");
        }

        async fn orphan(&mut self) {
            self.holder.kill().await.unwrap();
            self.holder.wait().await.unwrap();
            self.echo().await;
        }

        async fn eof(&mut self) {
            // Only a guard: without it a writer that survives would hang the read.
            #[cfg(target_os = "linux")]
            assert!(self.bound.exit_notification(30_000), "the writer survives");
            assert_eq!(self.output.read(&mut [0]).await.unwrap(), 0);
        }
    }

    /// hgl-ai#4880: the holder ends at TERM, and its child neither ends nor has the lock.
    #[tokio::test(start_paused = true)]
    async fn a_child_that_closed_the_lock_is_ended_after_its_holder() {
        if !alone("a_child_that_closed_the_lock_is_ended_after_its_holder") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let mut writer = Writer::start(&runs).await;
        runs.settle().await.unwrap();
        writer.eof().await;
    }

    /// Stand in for cap. Its command starts a new session and leaves a cat
    /// behind. Only cat writes back on stderr after the supervisor exits.
    #[cfg(target_os = "macos")]
    #[test]
    fn session_supervisor() {
        use std::os::unix::process::CommandExt as _;
        if std::env::var_os("HGL_AI_TEST_SESSION").is_none() {
            return;
        }
        let fd = std::env::var("HGL_AI_TEST_FD")
            .unwrap()
            .parse::<i32>()
            .unwrap();
        let input = if fd == 9 { 8 } else { 9 };
        let script =
            format!("exec {input}<&0; (exec {fd}>&-; exec cat >&2) <&{input} & echo $! >&2");
        let mut cmd = std::process::Command::new("bash");
        cmd.args(["-c", &script]);
        // SAFETY: setsid is async-signal-safe, as in cap's container session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Check the inputs consumed by cap's run_groups::prepare_record
        // independently of the names used by the roles launcher.
        let path = PathBuf::from(std::env::var_os("HGL_AI_RUN_GROUPS").unwrap());
        assert!(path.is_absolute() && path.ends_with("host-a=demo=12.run.groups"));
        let guard = registration::acquire(&path, "register").unwrap();
        let run = std::env::var("HGL_AI_RUN").unwrap();
        assert!(!run.is_empty());
        assert_eq!(
            std::fs::read_to_string(path.with_extension("lock")).unwrap(),
            run
        );
        let kept: Kept = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(kept.boot, boot().unwrap());
        // SAFETY: getpgrp reads no memory.
        let supervisor = unsafe { libc::getpgrp() };
        assert!(kept.groups.0.contains_key(&supervisor));
        let publish = registration::publisher(&path, kept.groups, guard).unwrap();
        cmd.env_remove("HGL_AI_RUN_GROUPS");
        // SAFETY: publisher only writes a prepared record and renames it.
        unsafe { cmd.pre_exec(publish) };
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        assert!(child.wait().unwrap().success());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(start_paused = true)]
    async fn the_adaptor_session_survives_the_supervisor() {
        if !alone("the_adaptor_session_survives_the_supervisor") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "run_lock::tests::session_supervisor"])
            .env("HGL_AI_TEST_SESSION", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let idle = runs.settle().await.unwrap();
        cmd.env("HGL_AI_TEST_FD", idle.0.as_raw_fd().to_string());
        idle.give(&mut cmd).unwrap();
        let mut cap = cmd.spawn().unwrap();
        drop(cmd);
        let mut input = cap.stdin.take().unwrap();
        let mut out = BufReader::new(cap.stderr.take().unwrap());
        assert!(cap.wait().await.unwrap().success());
        let mut line = String::new();
        out.read_line(&mut line).await.unwrap();
        let pid = line.trim().parse::<i32>().unwrap();
        let marker = std::fs::read_to_string(&runs.path).unwrap();
        for phase in ["fork", "register"] {
            let held = registration::acquire(&runs.path, phase).unwrap();
            assert_eq!(runs.settle().await.err().unwrap().to_string(), "in-use");
            assert_eq!(std::fs::read_to_string(&runs.path).unwrap(), marker);
            drop(held);
        }
        let groups = runs.load().unwrap();
        assert_eq!(groups.0.len(), 2);
        // SAFETY: getpgid reads no memory.
        let group = unsafe { libc::getpgid(pid) };
        assert!(groups.0.contains_key(&group));
        for _ in 0..2 {
            input.write_all(b"up\n").await.unwrap();
            line.clear();
            out.read_line(&mut line).await.unwrap();
            assert_eq!(line, "up\n");
            assert_eq!(runs.settle().await.err().unwrap().to_string(), "in-use");
            assert_eq!(std::fs::read_to_string(&runs.path).unwrap(), marker);
        }
        drop(input);
        assert_eq!(out.read(&mut [0]).await.unwrap(), 0);
        runs.settle().await.unwrap();
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test(start_paused = true)]
    async fn the_last_holder_ended_before_the_first_look() {
        if !alone("the_last_holder_ended_before_the_first_look") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let mut writer = Writer::start(&runs).await;
        writer.orphan().await;
        // The launch alone must publish bridge's Kept format.
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(runs.kept()).unwrap()).unwrap();
        assert_eq!(record["boot"], boot().unwrap());
        // SAFETY: getpgid only reads the group number.
        let group = unsafe { libc::getpgid(writer.pid) };
        assert_eq!(record["groups"][group.to_string()], serde_json::json!([]));
        let marker = std::fs::read(&runs.path).unwrap();
        for _ in 0..2 {
            assert_eq!(runs.settle().await.err().unwrap().to_string(), "in-use");
            assert_eq!(std::fs::read(&runs.path).unwrap(), marker);
            assert!(imp::of(writer.pid).is_some());
            writer.echo().await;
        }
        writer.input.shutdown().await.unwrap();
        drop(writer.input);
        assert_eq!(writer.output.read(&mut [0]).await.unwrap(), 0);
        runs.settle().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn an_older_unreadable_process_does_not_hold_the_checkout() {
        if !alone("an_older_unreadable_process_does_not_hold_the_checkout") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let mut old = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let target = PathBuf::from(format!("/proc/{}/environ", old.id().unwrap()));
        let mut writer = Writer::start(&runs).await;
        writer.orphan().await;
        let denied = std::cell::Cell::new(false);
        let environ = |path: &std::path::Path| {
            if path == target {
                denied.set(true);
                Err(std::io::ErrorKind::PermissionDenied.into())
            } else {
                std::fs::read(path)
            }
        };
        runs.settle_with(|path, file, run, _| {
            imp::scan(path, file, run, hgl_ai_kit::adaptor::proc::started, environ)
        })
        .await
        .unwrap();
        assert!(denied.get());
        writer.eof().await;
        assert!(old.try_wait().unwrap().is_none());
        old.kill().await.unwrap();
    }

    /// [`RunLock::settle`] where the kernel refuses the environment of `pid`, and whether it
    /// was asked for.
    #[cfg(target_os = "linux")]
    async fn settle_refused(runs: &RunLock, pid: i32) -> (Result<Idle>, bool) {
        let target = PathBuf::from(format!("/proc/{pid}/environ"));
        let denied = std::cell::Cell::new(false);
        let environ = |path: &std::path::Path| {
            if path == target {
                denied.set(true);
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            std::fs::read(path)
        };
        let started = hgl_ai_kit::adaptor::proc::started;
        let idle = runs
            .settle_with(|path, file, run, _| imp::scan(path, file, run, started, environ))
            .await;
        (idle, denied.get())
    }

    /// hgl-ai#6097: it started after the run, so its age does not clear it.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_younger_unreadable_process_does_not_hold_the_checkout() {
        if !alone("a_younger_unreadable_process_does_not_hold_the_checkout") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let mut writer = Writer::start(&runs).await;
        writer.orphan().await;
        let mut other = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = other.id().unwrap() as i32;
        let (idle, denied) = settle_refused(&runs, pid).await;
        drop(idle.unwrap());
        assert!(denied);
        writer.eof().await;
        // The marker of a role that recorded nothing else.
        std::fs::write(&runs.path, b"previous-run").unwrap();
        let (idle, denied) = settle_refused(&runs, pid).await;
        drop(idle.unwrap());
        assert!(denied);
        assert!(other.try_wait().unwrap().is_none());
        other.kill().await.unwrap();
    }

    /// The hard realtime limit of this process.
    #[cfg(target_os = "linux")]
    fn realtime() -> u64 {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit only writes the struct.
        let got = unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &mut limit) };
        assert_eq!(got, 0);
        limit.rlim_max
    }

    /// A finite limit that this account may set, also where it has one already.
    #[cfg(target_os = "linux")]
    fn finite() -> u64 {
        realtime().min(1000)
    }

    /// An account with a hard limit gets no mark. The writer is as in the case below.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_recorded_writer_is_ended_where_there_is_no_room_for_a_mark() {
        if !alone("a_recorded_writer_is_ended_where_there_is_no_room_for_a_mark") {
            return;
        }
        // This process is alone, so no other case has the limit.
        let limit = libc::rlimit {
            rlim_cur: finite(),
            rlim_max: finite(),
        };
        // SAFETY: setrlimit only reads the struct.
        let set = unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &limit) };
        assert_eq!(set, 0);
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let mut writer = Writer::start_as(&runs, r#"setsid env -i "$(command -v cat)""#).await;
        let limits = std::fs::read(format!("/proc/{}/limits", writer.pid)).unwrap();
        let run = std::fs::read_to_string(&runs.path).unwrap();
        assert!(!mark::has(&limits, mark::of(&run).unwrap()));
        let found = writer.given.record().unwrap();
        assert!(found.keys().any(|p| p.pid == writer.pid));
        drop(found);
        writer.orphan().await;
        drop(settle_refused(&runs, writer.pid).await.0.unwrap());
        writer.eof().await;
    }

    /// What cap launches leads a session of its own, also where it has no slice. Here the
    /// supervisor is gone before the first look. The writer has no lock, no parent of the
    /// run, another group and session, and an empty environment, and ignores TERM.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_writer_that_only_its_mark_ties_to_the_run_is_ended() {
        if !alone("a_writer_that_only_its_mark_ties_to_the_run_is_ended") {
            return;
        }
        if realtime() != libc::RLIM_INFINITY {
            // The case above has what holds for such an account.
            eprintln!("not run: this account has a hard RLIMIT_RTTIME, so a run gets no mark");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        for refused in [true, false] {
            let cat = r#"setsid env -i "$(command -v cat)""#;
            let mut writer = Writer::start_as(&runs, cat).await;
            // SAFETY: getsid reads no memory.
            assert_eq!(unsafe { libc::getsid(writer.pid) }, writer.pid);
            let environ = std::fs::read(format!("/proc/{}/environ", writer.pid));
            assert!(environ.unwrap().is_empty());
            writer.orphan().await;
            let idle = if refused {
                settle_refused(&runs, writer.pid).await.0
            } else {
                runs.settle().await
            };
            drop(idle.unwrap());
            writer.eof().await;
        }
    }

    /// It has no lock, no name, no mark, and a group and session of its own. It is known
    /// from a look while the supervisor was its parent: the role's during the run, or the
    /// first one of the recovery, whose TERM ends that parent and which the writer ignores.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_writer_that_lost_its_mark_is_still_known() {
        if !alone("a_writer_that_lost_its_mark_is_still_known") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let known = runs.path.with_extension("known");
        for during in [true, false] {
            let max = finite();
            let cat = format!(r#"setsid prlimit --rttime={max}:{max} env -i "$(command -v cat)""#);
            let mut writer = Writer::start_as(&runs, &cat).await;
            let limits = std::fs::read(format!("/proc/{}/limits", writer.pid)).unwrap();
            assert!(!mark::has(
                &limits,
                mark::of(&std::fs::read_to_string(&runs.path).unwrap()).unwrap()
            ));
            assert!(!known.exists());
            if during {
                writer.given.record().unwrap();
                assert!(known.exists());
                writer.orphan().await;
            }
            drop(settle_refused(&runs, writer.pid).await.0.unwrap());
            writer.eof().await;
            assert!(!known.exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_live_writer_keeps_the_run_id() {
        if !alone("an_unreadable_live_writer_keeps_the_run_id") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let mut writer = Writer::start(&runs).await;
        writer.orphan().await;
        let pid = writer.pid;
        let bound = imp::bind(pid).unwrap().unwrap();
        let marker = std::fs::read(&runs.path).unwrap();
        assert_eq!(marker.len(), 32, "bridge reads the plain run ID");
        let since = runs.path.with_extension("since");
        let before = std::fs::read(&since).unwrap();
        assert!(before.starts_with(&marker));
        let of_writer = |file: &str| PathBuf::from(format!("/proc/{pid}/{file}"));
        for fail in ["stat", "limits", "environ"] {
            let failed = std::cell::Cell::new(false);
            let started = |p| {
                if fail == "stat" && p == pid {
                    failed.set(true);
                    // The kit returns None for EMFILE as well as a vanished pid.
                    None
                } else {
                    hgl_ai_kit::adaptor::proc::started(p)
                }
            };
            let read = |path: &std::path::Path| {
                if path == of_writer(fail) {
                    failed.set(true);
                    Err(std::io::Error::from_raw_os_error(libc::EMFILE))
                } else if fail == "environ" && path == of_writer("limits") {
                    // As of a run that an older role launched without a mark.
                    Ok(Vec::new())
                } else {
                    std::fs::read(path)
                }
            };
            let result = runs
                .settle_with(|path, file, run, _| imp::scan(path, file, run, started, read))
                .await;
            assert!(failed.get());
            assert_eq!(std::fs::read(&since).unwrap(), before);
            assert_eq!(result.err().unwrap().to_string(), "in-use");
            assert_eq!(std::fs::read(&runs.path).unwrap(), marker);
            writer.echo().await;
        }
        runs.settle().await.unwrap();
        // The kernel can release the environment before notifying pidfds.
        // The timeout only guards against a hang waiting for that notification.
        assert!(bound.exit_notification(30_000));
        writer.eof().await;
        assert!(std::fs::read(&runs.path).unwrap().is_empty());
        assert!(!since.exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_process_reaped_between_bind_and_stat_is_gone() {
        if !alone("a_process_reaped_between_bind_and_stat_is_gone") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        std::fs::write(&runs.path, b"previous-run").unwrap();
        let child = std::process::Command::new("cat")
            .env(RUN_ENV, "previous-run")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let child = std::cell::RefCell::new(Some(child));
        let started = |p| {
            if p == pid {
                let mut cat = child.borrow_mut().take().unwrap();
                cat.kill().unwrap();
                cat.wait().unwrap();
                None
            } else {
                hgl_ai_kit::adaptor::proc::started(p)
            }
        };
        runs.settle_with(|path, file, run, _| {
            imp::scan(path, file, run, started, |path| std::fs::read(path))
        })
        .await
        .unwrap();
        assert!(child.borrow().is_none());
    }
}
