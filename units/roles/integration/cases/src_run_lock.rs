#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;

    fn lock(dir: &tempfile::TempDir) -> RunLock {
        let env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        RunLock::new(&env, "host-a=demo=12").unwrap()
    }

    /// The shortest grace there is, for a case that waits it out.
    fn shortest_grace(dir: &tempfile::TempDir) -> Env {
        let host = dir.path().join("host.toml");
        std::fs::write(&host, "[roles]\nrun_grace = \"11s\"\n").unwrap();
        let env = [
            ("XDG_STATE_HOME".into(), dir.path().into()),
            ("HGL_AI_HOST_FILE".into(), host.into()),
        ];
        env.into()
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

    #[cfg(not(target_os = "linux"))]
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
    }

    #[cfg(not(target_os = "linux"))]
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    #[cfg(not(target_os = "linux"))]
    use tokio::process::{Child, ChildStdin, ChildStdout};

    #[cfg(not(target_os = "linux"))]
    struct Writer {
        holder: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
        pid: i32,
    }

    #[cfg(not(target_os = "linux"))]
    impl Writer {
        async fn start(runs: &RunLock) -> Self {
            let idle = runs.settle().await.unwrap();
            let fd = idle.0.as_raw_fd();
            // Give the background cat a pipe even in a non-interactive shell.
            let input = if fd == 9 { 8 } else { 9 };
            let child = format!("trap '' TERM; exec {fd}>&-; exec cat");
            let script = format!("exec {input}<&0; ({child}) <&{input} & echo $!; wait");
            let mut cmd = tokio::process::Command::new("bash");
            cmd.args(["-c", &script])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .process_group(0)
                .kill_on_drop(true);
            idle.give(&mut cmd).unwrap();
            let mut holder = cmd.spawn().unwrap();
            drop(cmd);
            let input = holder.stdin.take().unwrap();
            let mut output = BufReader::new(holder.stdout.take().unwrap());
            let mut line = String::new();
            output.read_line(&mut line).await.unwrap();
            let mut writer = Self {
                holder,
                input,
                output,
                pid: line.trim().parse().unwrap(),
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
            assert_eq!(self.output.read(&mut [0]).await.unwrap(), 0);
        }
    }

    /// hgl-ai#4880: the holder ends at TERM, and its child neither ends nor has the lock. The
    /// clock runs: a paused one goes on to KILL and past it before the processes can end.
    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn a_child_that_closed_the_lock_is_ended_after_its_holder() {
        if !alone("a_child_that_closed_the_lock_is_ended_after_its_holder") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = RunLock::new(&shortest_grace(&dir), "host-a=demo=12").unwrap();
        let mut writer = guarded(Writer::start(&runs)).await;
        // The child ignores TERM and its input stays open, so only the KILL ends it.
        let idle = guarded(runs.settle()).await.unwrap();
        // The pipe closed with its last holder.
        guarded(writer.eof()).await;
        drop(idle);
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

    /// The lock of a run whose slice is the directory that comes with it. No kernel fills it:
    /// the case says what is in the slice.
    #[cfg(target_os = "linux")]
    fn recorded(dir: &tempfile::TempDir) -> (RunLock, PathBuf) {
        let root = dir.path().join("cgroup");
        let env = [
            ("XDG_STATE_HOME".into(), dir.path().into()),
            ("HGL_AI_TEST_CGROUPS".into(), root.clone().into()),
        ];
        let runs = RunLock::new(&env.into(), "host-a=demo=12").unwrap();
        let slice = "app-hgl_ai_cap_1_0_2.slice";
        let group = root.join(slice);
        std::fs::create_dir_all(&group).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "").unwrap();
        std::fs::write(group.join("cgroup.kill"), "").unwrap();
        as_cap(&recorded_at(&runs), slice, &format!("/{slice}"));
        std::fs::write(&runs.path, EARLIER).unwrap();
        (runs, group)
    }

    #[cfg(target_os = "linux")]
    const EARLIER: &str = "earlierrun";

    #[cfg(target_os = "linux")]
    fn recorded_at(runs: &RunLock) -> PathBuf {
        record(&runs.path, EARLIER)
    }

    #[cfg(target_os = "linux")]
    fn as_cap(record: &std::path::Path, slice: &str, cgroup: &str) {
        let boot = boot().unwrap();
        let text = serde_json::json!({"slice":slice,"cgroup":cgroup,"boot_id":boot});
        std::fs::write(record, text.to_string()).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn cat() -> tokio::process::Child {
        tokio::process::Command::new("setsid")
            .args(["env", "-i", "/bin/cat"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    /// The process has a session of its own, no lock and no environment.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_populated_slice_holds_the_checkout_and_an_emptied_one_frees_it() {
        use std::os::unix::process::ExitStatusExt as _;
        if !alone("a_populated_slice_holds_the_checkout_and_an_emptied_one_frees_it") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (runs, group) = recorded(&dir);
        let (mut inside, mut outside) = (cat(), cat());
        let events = group.join("cgroup.events");
        std::fs::write(&events, "populated 1\n").unwrap();
        // A scope is a group below the slice.
        let scope = group.join("run-1.scope");
        std::fs::create_dir(&scope).unwrap();
        let pid = inside.id().unwrap();
        std::fs::write(scope.join("cgroup.procs"), format!("{pid}\n")).unwrap();
        let held = runs.settle().await.err().unwrap();
        assert_eq!(held.to_string(), "in-use");
        assert!(format!("{held:#}").contains("survives"), "{held:#}");
        let ended = inside.wait().await.unwrap();
        assert_eq!(ended.signal(), Some(libc::SIGTERM));
        let killed = std::fs::read_to_string(group.join("cgroup.kill")).unwrap();
        assert!(killed.starts_with('1'));
        assert!(recorded_at(&runs).exists(), "the next try needs it");
        // A KILL that is refused is part of the reason.
        std::fs::remove_file(group.join("cgroup.kill")).unwrap();
        std::fs::create_dir(group.join("cgroup.kill")).unwrap();
        let held = runs.settle().await.err().unwrap();
        assert!(format!("{held:#}").contains("no KILL"), "{held:#}");
        std::fs::write(&events, "populated 0\n").unwrap();
        runs.settle().await.unwrap();
        assert!(!recorded_at(&runs).exists());
        assert!(std::fs::read(&runs.path).unwrap().is_empty());
        // What is in no slice of the run is nothing to it.
        assert!(outside.try_wait().unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_slice_that_cannot_be_read_holds_its_checkout_and_says_why() {
        if !alone("a_slice_that_cannot_be_read_holds_its_checkout_and_says_why") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (runs, group) = recorded(&dir);
        std::fs::create_dir(group.join("cgroup.events")).unwrap();
        let held = runs.settle().await.err().unwrap();
        assert_eq!(held.to_string(), "in-use");
        assert!(format!("{held:#}").contains("control group"), "{held:#}");
        assert!(recorded_at(&runs).exists());
        let killed = std::fs::read(group.join("cgroup.kill")).unwrap();
        assert!(killed.is_empty(), "it was signalled");
        // Another run is not held by it.
        let env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        let other = RunLock::new(&env, "host-a=demo=13").unwrap();
        other.settle().await.unwrap();
    }

    /// While cap lives, its command can still start in the slice.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn an_empty_slice_is_free_only_once_cap_has_ended() {
        if !alone("an_empty_slice_is_free_only_once_cap_has_ended") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (runs, group) = recorded(&dir);
        std::fs::write(group.join("cgroup.events"), "populated 0\n").unwrap();
        let cap = crate::turn::open_lock(&runs.path).unwrap();
        assert!(taken(&cap).unwrap());
        let held = runs.settle().await.err().unwrap();
        assert_eq!(held.to_string(), "in-use");
        assert!(format!("{held:#}").contains("the cap"), "{held:#}");
        drop(cap);
        runs.settle().await.unwrap();
    }

    async fn guarded<T>(event: impl Future<Output = T>) -> T {
        let hang = Duration::from_secs(60);
        // test-sleeps: exception: only guards a hang around an event wait on real processes.
        let event = tokio::time::timeout(hang, event);
        event.await.expect("the event did not come")
    }

    /// The same with the kernel's own groups, where the user's systemd can be reached.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_hidden_child_in_a_real_slice_is_found_and_ended() {
        use std::process::{Command, Stdio};
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
        if !alone("a_hidden_child_in_a_real_slice_is_found_and_ended") {
            return;
        }
        let quiet = ["--user", "--scope", "--quiet", "--collect"];
        let scope = Command::new("systemd-run")
            .args(quiet)
            .args(["--", "true"])
            .output();
        if !scope.is_ok_and(|out| out.status.success()) {
            eprintln!("skipped: systemd-run --user --scope is not available here");
            return;
        }
        let show = ["--user", "show", "--property=ControlGroup", "--value"];
        let app = Command::new("systemctl")
            .args(show)
            .arg("app.slice")
            .output()
            .unwrap();
        let app = String::from_utf8(app.stdout).unwrap();
        let slice = format!("app-hgl_ai_cap_test{}.slice", uuid::Uuid::new_v4().simple());
        let dir = tempfile::tempdir().unwrap();
        let runs = RunLock::new(&shortest_grace(&dir), "host-a=demo=12").unwrap();
        let idle = runs.settle().await.unwrap();
        // It closes the lock and ignores TERM. Its end closes the pipe.
        let fd = idle.0.as_raw_fd();
        let input = if fd == 9 { 8 } else { 9 };
        let hidden = format!("trap \"\" TERM; exec {fd}>&-; echo ready; read -r _");
        let mut cmd = tokio::process::Command::new("systemd-run");
        cmd.args(quiet)
            .arg(format!("--slice={slice}"))
            .args(["--", "bash", "-c"])
            .arg(format!(
                "exec {input}<&0; setsid env -i /bin/bash -c '{hidden}' <&{input} & read -r _"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let record = idle.slice_record().unwrap();
        idle.give(&mut cmd).unwrap();
        as_cap(&record, &slice, &format!("{}/{slice}", app.trim()));
        let mut holder = cmd.spawn().unwrap();
        drop(cmd);
        // Open until the end, so nothing ends with its input.
        let _input = holder.stdin.take();
        let mut output = BufReader::new(holder.stdout.take().unwrap());
        let mut line = String::new();
        guarded(output.read_line(&mut line)).await.unwrap();
        assert_eq!(line, "ready\n");
        holder.kill().await.unwrap();
        let file = crate::turn::open_lock(&runs.path).unwrap();
        let group = runs.group(&file).unwrap().expect("the slice is populated");
        assert!(taken(&file).unwrap());
        drop(file);
        // It ignores TERM and its input stays open, so only the KILL to its group ends it.
        let idle = guarded(runs.settle()).await.unwrap();
        let events = std::fs::read_to_string(group.join("cgroup.events")).unwrap_or_default();
        assert!(!events.contains("populated 1"), "{events}");
        assert!(!record.exists());
        // The pipe closed with its last holder.
        assert_eq!(guarded(output.read(&mut [0])).await.unwrap(), 0);
        drop(idle);
        runs.settle().await.unwrap();
    }

    /// Its slice was never recorded, so its environment is all that tells of it.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_run_of_an_earlier_version_holds_its_checkout_and_gets_no_signal() {
        use std::process::Stdio;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        if !alone("a_run_of_an_earlier_version_holds_its_checkout_and_gets_no_signal") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let run = uuid::Uuid::new_v4().simple().to_string();
        crate::turn::open_lock(&runs.path).unwrap();
        std::fs::write(&runs.path, &run).unwrap();
        // From before a roll back, of a run that is over. It says nothing of this one.
        std::fs::write(recorded_at(&runs), "").unwrap();
        // It does not have the lock.
        let mut writer = tokio::process::Command::new("setsid")
            .arg("cat")
            .env(RUN_ENV, &run)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = writer.stdin.take().unwrap();
        let mut output = writer.stdout.take().unwrap();
        for _ in 0..2 {
            let held = runs.settle().await.err().unwrap();
            assert_eq!(held.to_string(), "in-use");
            assert!(format!("{held:#}").contains("earlier version"), "{held:#}");
            assert_eq!(std::fs::read_to_string(&runs.path).unwrap(), run);
            input.write_all(b"x").await.unwrap();
            assert_eq!(output.read(&mut [0]).await.unwrap(), 1);
        }
        drop(input);
        assert!(writer.wait().await.unwrap().success());
        // This version leaves a record before the ID, so the ID alone holds nothing then.
        let idle = runs.settle().await.unwrap();
        let record = idle.slice_record().unwrap();
        assert!(!record.exists(), "a launch that stops here leaves none");
        idle.give(&mut tokio::process::Command::new("true"))
            .unwrap();
        assert!(std::fs::read(&record).unwrap().is_empty());
        assert!(!std::fs::read(&runs.path).unwrap().is_empty());
        runs.settle().await.unwrap();
        assert!(!record.exists());
    }
}
