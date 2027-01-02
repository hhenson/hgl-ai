/// A packed command that leaves the file `ran`, and its launcher.
#[cfg(feature = "integration")]
struct Probe {
    dir: tempfile::TempDir,
    cmd: Command,
    launcher: Launcher,
}

#[cfg(feature = "integration")]
impl Probe {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("probe");
        std::fs::write(&program, b"#!/bin/sh\ntouch ran\n").unwrap();
        let all = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&program, all).unwrap();
        let cmd = packed::command(dir.path(), "./probe", &Default::default()).unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        Self { dir, cmd, launcher }
    }
    fn launch(&self) -> Launch {
        let mut launch = self.launcher.start("step", &[self.dir.path()]).unwrap();
        launch.packed = true;
        launch
    }
    fn run(&self, launch: Launch, cancel: &Cancel) -> StepRun {
        launch.run_piped(&self.cmd, CapSpec::new(1 << 30), &self.log(), cancel)
    }
    fn log(&self) -> std::path::PathBuf {
        self.dir.path().join("log")
    }
    fn ran(&self) -> bool {
        self.dir.path().join("ran").exists()
    }
}

#[cfg(feature = "integration")]
#[test]
fn cancellation_after_gate_permit_waits_for_cap_before_releasing_the_lane() {
    let probe = Probe::new();
    let mut launch = probe.launch();
    let cancel = Cancel::default();
    let stop = cancel.clone();
    launch.before_permit = Some(Box::new(|child| {
        // SAFETY: this is the unreaped gate, blocked before its first read.
        let pid = child.id() as i32;
        let mut status = 0;
        unsafe {
            assert_eq!(libc::kill(pid, libc::SIGSTOP), 0);
            assert_eq!(libc::waitpid(pid, &mut status, libc::WUNTRACED), pid);
        }
        assert!(libc::WIFSTOPPED(status));
    }));
    launch.after_permit = Some(Box::new(move |child| {
        stop.cancel();
        // SAFETY: the same stopped gate is still our child.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGCONT) }, 0);
    }));
    let result = probe.run(launch, &cancel);
    assert!(result.stopped && result.launched.is_none(), "{result:?}");
    assert!(!probe.ran());
    assert!(!probe.launcher.fenced());
    assert_eq!(probe.launcher.take_over().unwrap(), Survey::default());
    let result = probe.run(probe.launch(), &Cancel::default());
    assert_eq!(result.exit, Some(0), "{result:?}");
    assert!(probe.ran());
    assert!(std::fs::read(probe.log()).unwrap().is_empty());
}

/// An end of the run is under way when cap lets the command go. The wait for what comes of it
/// is no part of the step's time: cap ends first, and the next one starts after the wait.
#[cfg(feature = "integration")]
#[test]
fn a_step_that_is_held_back_gives_its_cap_up_and_starts_anew() {
    use std::sync::Mutex;
    struct Ends {
        goes_on: bool,
        cap: PathBuf,
        seen: Arc<Mutex<Vec<(&'static str, usize)>>>,
    }
    impl Ends {
        /// The commands that were started by now and have not ended in order.
        fn see(&self, what: &'static str) -> usize {
            let mut seen = self.seen.lock().unwrap();
            let records = Records::new(self.cap.clone()).live().unwrap();
            seen.push((what, records));
            seen.iter().filter(|(w, _)| *w == what).count()
        }
    }
    impl crate::exec::Launches for Ends {
        fn goes_on(&self, _: &Cancel) -> bool {
            self.see("asks") == 1 || self.goes_on
        }
        fn hold(&self) -> io::Result<Option<Box<dyn Send>>> {
            Ok((self.see("starts") > 1).then(|| Box::new(()) as Box<dyn Send>))
        }
    }
    for goes_on in [true, false] {
        let probe = Probe::new();
        let cancel = Cancel::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        cancel.set_launches(Ends {
            goes_on,
            cap: probe.dir.path().join("records"),
            seen: seen.clone(),
        });
        let mut ran_before = Vec::new();
        let result = crate::exec::until_let(&cancel, || {
            ran_before.push(probe.ran());
            probe.run(probe.launch(), &cancel)
        });
        assert_eq!(ran_before, [false, false]);
        assert_eq!(probe.ran(), goes_on, "{result:?}");
        assert_eq!(result.exit, goes_on.then_some(0));
        assert_eq!((result.stopped, result.held_back), (!goes_on, false));
        // One command each time, so the first had ended before the second asked.
        let steps = ["asks", "starts", "asks", "starts"].map(|what| (what, 1));
        let count = if goes_on { 4 } else { 3 };
        assert_eq!(*seen.lock().unwrap(), steps[..count]);
        assert!(!probe.launcher.fenced());
        assert_eq!(probe.launcher.take_over().unwrap(), Survey::default());
    }
}

/// The look at what another tester left can fail after this launch was made.
#[cfg(feature = "integration")]
#[test]
fn a_fence_that_comes_after_the_launch_was_made_stops_its_command() {
    let probe = Probe::new();
    for seen in [None, Some(false)] {
        let mut launch = probe.launch();
        let fence = probe.launcher.fenced.clone();
        launch.before_permit = Some(Box::new(move |_| fence.look(seen)));
        let result = probe.run(launch, &Cancel::default());
        assert_eq!(probe.ran(), seen.is_some(), "{result:?}");
        assert_eq!(result.launched.is_some(), seen.is_some());
        // Its cap ended in order, so only the failed look is in the way.
        let why = seen.is_none().then_some(super::super::Why::Unseen);
        assert_eq!(result.error.as_deref(), why.map(|why| why.text()));
        assert_eq!(probe.launcher.why(), why);
        probe.launcher.fenced.look(Some(false));
        assert!(probe.launcher.check().is_ok());
    }
}

#[cfg(feature = "integration")]
#[test]
fn without_a_slice_a_step_runs_at_the_nice_value_of_the_weight() {
    // Run this case inside the packed step to read its own priority. On
    // macOS ps can fail before reporting a value, and nice needs a command.
    if std::env::var_os("TESTER_NICE_PROBE").is_some() {
        let nice = crate::exec::share::own_nice();
        std::fs::write("nice", nice.to_string()).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::copy(std::env::current_exe().unwrap(), root.join("probe")).unwrap();
    let case = "./probe --exact exec::launch::tests::without_a_slice_a_step_runs_at_the_nice_value_of_the_weight";
    let env = [("TESTER_NICE_PROBE".to_owned(), "1".to_owned())];
    let cmd = packed::command(root, case, &env.into()).unwrap();
    let own = crate::exec::share::own_nice();
    for (weight, nice) in [(100, 0), (50, 3)] {
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit)
            .following_weight(move || weight);
        let mut launch = launcher.start("step", &[root]).unwrap();
        launch.packed = true;
        let log = root.join("log");
        let result = launch.run_piped(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
        assert_eq!(result.exit, Some(0), "{result:?}");
        let shown = std::fs::read_to_string(root.join("nice")).unwrap();
        std::fs::remove_file(root.join("nice")).unwrap();
        // The value itself, not so much more than the tester has.
        assert_eq!(shown.trim(), nice.max(own).to_string(), "{weight}");
    }
}

#[cfg(feature = "integration")]
#[test]
fn a_step_counts_no_cpu_time_of_a_step_beside_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    use std::io::{Read, Write};
    // The idle step holds a pipe open from before the busy one starts
    // until after it has ended. The test holds both pipes at both ends,
    // so no open waits, and a line on drop frees whoever still reads.
    struct Line(std::fs::File);
    impl Drop for Line {
        fn drop(&mut self) {
            let _ = self.0.write_all(b"\n");
        }
    }
    let pipe = |name: &str| {
        let path = root.join(name);
        let raw = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path in this test's directory.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        let mut both = std::fs::OpenOptions::new();
        both.read(true).write(true).open(path).unwrap()
    };
    let (mut begun, end) = (pipe("begun"), pipe("end"));
    let program = |name: &str, body: &str| {
        let path = root.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        packed::command(root, &format!("./{name}"), &Default::default()).unwrap()
    };
    let idle = program("idle", "echo >begun; read -r line <end");
    let busy = program("busy", "i=0; while [ $i -lt 800000 ]; do i=$((i+1)); done");
    let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
    let run = |name: &str, cmd: &Command| {
        let mut launch = launcher.start(name, &[root]).unwrap();
        launch.packed = true;
        let log = root.join(format!("{name}.log"));
        let r = launch.run_piped(cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
        assert_eq!(r.exit, Some(0), "{r:?}");
        r.cpu.unwrap()
    };
    let (idle, busy) = std::thread::scope(|s| {
        // One that never began wakes this test when it ends.
        let ended = Line(begun.try_clone().unwrap());
        let idle = s.spawn(|| {
            let _ended = ended;
            run("idle", &idle)
        });
        // `end` itself stays open until both are over: the line waits in
        // it for an idle step that has not opened it yet.
        let end = Line(end.try_clone().unwrap());
        begun.read_exact(&mut [0]).unwrap();
        let busy = run("busy", &busy);
        drop(end);
        (idle.join().unwrap(), busy)
    });
    assert!(idle < busy / 2, "idle {idle:?}, busy {busy:?}");
}

#[cfg(feature = "integration")]
#[test]
fn cancelled_or_broken_gate_is_reaped_without_fencing_the_lane() {
    for broken in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[dir.path()]).unwrap();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        launch.before_permit = Some(Box::new(move |child| {
            if broken {
                // SAFETY: the gate is our own unreaped child.
                assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
                wait_for_exit(child).unwrap();
            } else {
                stop.cancel();
            }
        }));
        let result = launch.run_piped(
            &Command::new("/bin/false"),
            CapSpec::new(1 << 30),
            &dir.path().join("log"),
            &cancel,
        );
        assert!(result.launched.is_none(), "{result:?}");
        assert_eq!(result.stopped, !broken);
        assert_eq!(result.error.is_some(), broken);
        assert!(!launcher.fenced());
        assert_eq!(launcher.take_over().unwrap(), Survey::default());
        assert!(launcher.start("step", &[]).is_ok());
    }
}

#[cfg(feature = "integration")]
#[test]
fn cancellation_after_forwarding_preserves_the_result_for_takeover() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    let mut launch = launcher.start("step", &[dir.path()]).unwrap();
    let cancel = Cancel::default();
    let proof = std::fs::File::create_new(launch.recorded.as_ref().unwrap().0.evidence()).unwrap();
    proof.lock().unwrap();
    // Model cap after it has restored the disposition inherited across
    // exec. Hold publication until the real cancellation hook has fired.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", r#"
        printf R
        IFS= read -r run && test "$run" = run || exit 1
        printf D
        IFS= read -r publish || exit 1
        echo '{"cap":"result","status":0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false}' >&2
    "#]);
    let mut child = start_child(
        gate(&cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(proof),
    )
    .unwrap();
    let leader = launch.permit_gate(&mut child, &cancel).unwrap().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    let mut ack = [0];
    output.read_exact(&mut ack).unwrap();
    assert_eq!(ack, *b"R");
    let (pid, _hook) = launch
        .start_command(child.id(), leader, &mut input, &cancel)
        .unwrap()
        .unwrap();
    output.read_exact(&mut ack).unwrap();
    assert_eq!(ack, *b"D");
    cancel.cancel();
    input.write_all(b"publish\n").unwrap();
    wait_for_exit(&child).unwrap();
    *pid.lock().unwrap() = None;
    assert!(child.wait().unwrap().success());
    drop(launch.recorded.take());
    let survey = launcher.take_over().unwrap();
    assert_eq!(survey.proven, 1, "{survey:?}");
    assert!(!launcher.fenced());
}

#[cfg(feature = "integration")]
#[test]
fn cap_setup_refusal_does_not_fence_the_next_launch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
    // A regular file is an invalid writable grant. Cap exits 1 before
    // the inner helper can acknowledge readiness.
    let invalid = root.join("file");
    std::fs::write(&invalid, []).unwrap();
    let run = |grant: &Path| {
        launcher.start("step", &[grant]).unwrap().run_piped(
            Command::new("/bin/sh").args(["-c", "exit 0"]),
            CapSpec::new(1 << 30),
            &root.join("log"),
            &Cancel::default(),
        )
    };
    let result = run(&invalid);
    assert!(
        result.launched.is_none() && result.exit.is_none(),
        "{result:?}"
    );
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|e| e.contains("directory")),
        "{result:?}"
    );
    assert!(!launcher.fenced());
    assert_eq!(launcher.take_over().unwrap(), Survey::default());
    let next = run(&root);
    assert_eq!(next.exit, Some(0), "{next:?}");
}

#[cfg(feature = "integration")]
#[test]
fn takeover_recognizes_a_refusal_before_the_run_permit() {
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let launcher = Launcher::recorded(records.clone(), Method::Rlimit);
    let mut launch = launcher.start("step", &[dir.path()]).unwrap();
    let path = launch.recorded.as_ref().unwrap().0.evidence();
    let proof = std::fs::File::create_new(&path).unwrap();
    proof.lock().unwrap();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo 'cap: setup refused' >&2; exit 1"]);
    let mut child = start_child(gate(&cmd).stdin(Stdio::piped()).stderr(proof)).unwrap();
    launch
        .permit_gate(&mut child, &Cancel::default())
        .unwrap()
        .unwrap();
    drop(launch.recorded.take()); // owner lost before reading the refusal
    drop(child.stdin.take());
    let restart = Launcher::recorded(records, Method::Rlimit);
    let survey = restart.take_over().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(1));
    assert_eq!(survey.proven, 1, "{survey:?}");
    assert!(!path.exists());
    assert!(!restart.fenced());
    assert!(restart.start("step", &[]).is_ok());
}

#[cfg(feature = "integration")]
#[test]
fn gate_proves_owner_loss_before_permit() {
    let dir = tempfile::tempdir().unwrap();
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    let mut launch = launcher.start("step", &[dir.path()]).unwrap();
    let (mut held, _) = launch.recorded.take().unwrap();
    let proof = std::fs::File::create_new(held.evidence()).unwrap();
    proof.lock().unwrap();
    let mut child = start_child(
        gate(&Command::new("/bin/false"))
            .stdin(Stdio::piped())
            .stderr(proof),
    )
    .unwrap();
    held.set_container(Container::Gate).unwrap();
    drop(held);
    drop(child.stdin.take());
    let survey = launcher.take_over().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(125));
    assert_eq!(survey.proven, 1, "{survey:?}");
    assert!(!launcher.fenced());
}

#[cfg(feature = "integration")]
#[test]
fn installed_cap_drains_the_inner_command_after_owner_loss() {
    use std::io::BufRead;
    let Some(program) = std::env::var_os("HGL_AI_TEST_CAP") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    let mut launch = launcher.start("step", &[dir.path()]).unwrap();
    let path = launch.recorded.as_ref().unwrap().0.evidence();
    let proof = std::fs::File::create_new(&path).unwrap();
    proof.lock().unwrap();
    let mut command = cap_command(program);
    // The read holds the inner session until takeover. With no
    // nonce on the command, sweeping carriers cannot pass this.
    command
        .args(["1G", "--profile", PROFILE, "--writable"])
        .arg(dir.path())
        .args([
            "--",
            "/bin/sh",
            "-c",
            r#"exec 2>&1; echo "$$"; read -r line"#,
        ]);
    // Verify that cap still forwards TERM while supervising a live child
    // when the production gate supplied SIG_IGN on entry.
    let mut child = start_child(
        gate(&command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(proof),
    )
    .unwrap();
    let leader = launch
        .permit_gate(&mut child, &Cancel::default())
        .unwrap()
        .unwrap();
    let (mut held, _) = launch.recorded.take().unwrap();
    let mut ready = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    ready.read_line(&mut line).unwrap();
    let pid = line.trim().parse::<u32>().unwrap();
    assert_ne!(pid, child.id());
    held.set_container(Container::Cap {
        pid: child.id(),
        leader,
    })
    .unwrap();
    drop(held); // owner lost without normal cleanup
    let survey = launcher.take_over().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success());
    assert_eq!(survey.proven, 1, "{survey:?}");
    assert!(!path.exists());
    assert!(
        !crate::procs::list()
            .iter()
            .any(|p| p.pid == pid && !p.zombie)
    );
}

#[cfg(feature = "integration")]
#[test]
fn packed_entry_points_distinguish_spawn_errors_after_unpack_from_child_exits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
    std::fs::create_dir_all(root.join("units/demo/tests")).unwrap();
    std::fs::create_dir(root.join("artifacts")).unwrap();
    for (name, text) in [
        ("broken", "#!/no/such/interpreter\n"),
        ("exit", "#!/bin/sh\nexit \"$1\"\n"),
    ] {
        let path = root.join("units/demo/tests").join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let run = |script: &str| {
        let cmd = packed::command(root, script, &Default::default()).unwrap();
        let mut launch = launcher.start("step", &[root]).unwrap();
        launch.packed = true;
        launch.run_piped(
            &cmd,
            CapSpec::new(1 << 30),
            &root.join("log"),
            &Cancel::default(),
        )
    };
    for code in [125, 126, 127] {
        let result = run(&format!("units/demo/tests/exit {code}"));
        assert_eq!(result.exit, Some(code), "{result:?}");
        assert!(result.launched.is_some());
    }
    let result = run("cd units && cd demo && tests/exit 3");
    assert_eq!(result.exit, Some(3), "{result:?}");
    // One name can still be a link that leads out of the workspace.
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(outside.path().join("tests")).unwrap();
    std::fs::copy(
        root.join("units/demo/tests/exit"),
        outside.path().join("tests/exit"),
    )
    .unwrap();
    let link = root.join("out");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    let result = run("cd out && tests/exit 0");
    assert!(
        result.exit.is_none() && result.error.is_some(),
        "{result:?}"
    );
    std::fs::remove_file(link).unwrap();
    let broken = run("units/demo/tests/broken");
    assert!(
        broken.launched.is_none() && broken.error.is_some(),
        "{broken:?}"
    );
    assert!(
        Command::new("/usr/bin/tar")
            .current_dir(root)
            .args(["-cf", "artifacts/tests.tar", "units"])
            .status()
            .unwrap()
            .success()
    );
    std::fs::rename(root.join("units"), root.join("original")).unwrap();
    let result =
        run("tar -xf artifacts/tests.tar && cd units/demo && tests/exit 0 && tests/broken");
    assert!(root.join("units/demo/tests/broken").is_file());
    assert!(
        result.launched.is_none() && result.exit.is_none() && result.error.is_some(),
        "{result:?}"
    );
}

#[cfg(feature = "integration")]
#[test]
fn test_output_is_a_bounded_pipe_even_for_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    use std::os::unix::fs::PermissionsExt;
    let program = dir.path().join("verbose");
    std::fs::write(
        &program,
        r#"#!/bin/sh
test -p /dev/fd/1 && test -p /dev/fd/2 || exit 12
dd if=/dev/zero bs=1048576 count="$1" >&2
"#,
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (remaining, count) in [(PIPED_LOG_BYTES, 65), (12345, 1), (0, 1)] {
        let mut launch = launcher.start("step", &[dir.path()]).unwrap();
        launch.packed = true;
        launch.log_budget = remaining;
        let cmd = packed::command(
            dir.path(),
            &format!("./verbose {count}"),
            &Default::default(),
        )
        .unwrap();
        let run = launch.run_piped(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
        assert_eq!(run.exit, Some(0), "{run:?}");
        assert!(run.output_incomplete, "{run:?}");
        assert_eq!(log.metadata().unwrap().len(), remaining);
    }
}

#[cfg(feature = "integration")]
#[test]
fn child_diagnostics_are_separate_from_the_cap_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    let mut cmd = Command::new("/usr/bin/env");
    cmd.args([
        "-i",
        "/bin/sh",
        "-c",
        r#"test -n "$HGL_AI_RECORD" || exit 5
printf '%s\n' '{"cap":"result"}' >&2
printf unfinished >&2"#,
    ]);
    let run = launcher.start("step", &[dir.path()]).unwrap().run_piped(
        &cmd,
        CapSpec::new(1 << 30),
        &log,
        &Cancel::default(),
    );
    assert_eq!(run.exit, Some(0), "{run:?}");
    assert!(
        std::fs::read_to_string(log)
            .unwrap()
            .ends_with("unfinished")
    );
}

#[cfg(feature = "integration")]
#[test]
fn dropping_a_launch_sweeps_its_recorded_session() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let dir = tempfile::tempdir().unwrap();
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    let mut launch = launcher.start("step", &[dir.path()]).unwrap();
    let mut command = launch.tag(&Command::new("/bin/cat"));
    command.stdin(Stdio::piped());
    // SAFETY: setsid is async signal safe and has no arguments.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = start_child(&mut command).unwrap();
    let held = &mut launch.recorded.as_mut().unwrap().0;
    held.set_container(Container::Session {
        sid: Some(child.id()),
        leader: Some(leader_token(child.id()).unwrap()),
    })
    .unwrap();
    drop(launch);
    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    assert_eq!(launcher.records().unwrap().live().unwrap(), 0);
}

#[cfg(feature = "integration")]
#[test]
fn run_piped_writes_stop_reason_to_step_log_on_cancel() {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    struct Line(std::fs::File);
    impl Drop for Line {
        fn drop(&mut self) {
            let _ = self.0.write_all(b"\n");
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let pipe = |name: &str| {
        let path = root.join(name);
        let raw = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path in this test's directory.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        let mut both = std::fs::OpenOptions::new();
        both.read(true).write(true).open(path).unwrap()
    };
    let (mut begun, end) = (pipe("begun"), pipe("end"));
    let program = root.join("hold");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf 'partial line'\necho >begun\nread -r line <end\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cmd = packed::command(&root, "./hold", &Default::default()).unwrap();
    let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
    let mut launch = launcher.start("step", &[root.as_path()]).unwrap();
    launch.packed = true;
    let log = root.join("step.log");
    let cancel = Cancel::default();
    let result = std::thread::scope(|s| {
        let ended = Line(begun.try_clone().unwrap());
        let run = s.spawn(|| {
            let _ended = ended;
            launch.run_piped(&cmd, CapSpec::new(1 << 30), &log, &cancel)
        });
        let _end = Line(end);
        begun.read_exact(&mut [0]).unwrap();
        cancel.cancel();
        run.join().unwrap()
    });
    assert!(result.stopped, "{result:?}");
    assert_eq!(result.exit, Some(143), "{result:?}");
    let text = std::fs::read_to_string(&log).unwrap();
    let expected = "\nhgl-ai tester: step stopped: cancelled (exit 143)\n";
    assert!(text.starts_with("partial line"), "{text:?}");
    assert!(text.ends_with(expected), "{text:?}");

    let pre_log = root.join("pre.log");
    let pre_cancel = Cancel::default();
    pre_cancel.cancel();
    let mut launch = launcher.start("step", &[root.as_path()]).unwrap();
    launch.packed = true;
    let pre = launch.run_piped(&cmd, CapSpec::new(1 << 30), &pre_log, &pre_cancel);
    assert!(pre.stopped && pre.launched.is_none(), "{pre:?}");
    assert_eq!(
        std::fs::read_to_string(&pre_log).unwrap(),
        "hgl-ai tester: step stopped: cancelled\n"
    );
}
