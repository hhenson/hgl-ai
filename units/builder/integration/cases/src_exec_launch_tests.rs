/// The unit runs only after the durable record identifies its session.
#[cfg(feature = "integration")]
#[test]
fn a_local_tree_command_is_recorded_before_exec_and_fenced_after_signal_exit() {
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let launcher = Launcher::recorded(records.clone(), Method::Rlimit);
    let mut unit = Command::new("/bin/sh");
    unit.arg("-c")
        .arg(r#"test -s "$1/$HGL_AI_RECORD.json" && printf '%s' "$$""#)
        .arg("unit")
        .arg(&records);
    let reply = launcher
        .unit_output("tree", &[dir.path()], &mut unit)
        .unwrap();
    assert!(reply.status.success());
    assert!(!reply.stdout.is_empty());
    assert!(!launcher.unsettled());
    let mut killed = Command::new("/bin/sh");
    killed.args(["-c", "kill -TERM $$"]);
    assert!(
        launcher
            .unit_output("tree", &[dir.path()], &mut killed)
            .is_err()
    );
    assert!(launcher.settle_tree().is_err());
    drop(launcher);
    let next = Launcher::recorded(records, Method::Rlimit);
    assert_eq!(next.take_over().unwrap().dead, 1);
    assert!(next.settle_tree().is_err());
}

/// Git reads back every entry as it was, those of an included file too.
#[cfg(feature = "integration")]
#[test]
fn git_reads_the_written_configuration_as_the_accounts_own() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (home, copy) = (dir.path().join("home"), dir.path().join("copy"));
    std::fs::write(
        &home,
        "[include]\n path = more\n[user]\n name = \" A \\\"b\\\" ; # \\\\ \\t\\n\"\n flag\n empty =\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("more"),
        "[url \"https://forge.test/a \\\"b\\\\\"]\n insteadOf = x:\n insteadOf = y:\n",
    )
    .unwrap();
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_GLOBAL", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    write_git_config(&cmd, None, &copy, true).unwrap();
    let mode = copy.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let list = |file: &Path| {
        let out = Command::new("git")
            .args(["config", "--includes", "--null", "--list", "--file"])
            .arg(file)
            .output()
            .unwrap();
        assert!(out.status.success());
        let mut entries: Vec<_> = out.stdout.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
        entries.retain(|e| !e.starts_with(b"include."));
        entries
    };
    assert_eq!(list(&copy), list(&home));
    assert_eq!(list(&copy).len(), 6);
    std::fs::write(&home, "[broken").unwrap();
    assert!(write_git_config(&cmd, None, &dir.path().join("none"), true).is_err());
}

/// An include that depends on the repository holds for a command run there, and the
/// repository's own settings stay out of the copy.
#[cfg(feature = "integration")]
#[test]
fn conditional_includes_are_resolved_for_the_commands_repository() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let [repo, other, home] = ["repo", "other", "home"].map(|name| root.join(name));
    for (dir, branch) in [(&repo, "topic"), (&other, "main")] {
        let init = ["init", "--quiet", "--template=", "--initial-branch", branch];
        let out = Command::new("git").args(init).arg(dir).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let own = "[demo]\n own = 1\n[include]\n path = ../../more\n";
    std::fs::write(repo.join(".git/config"), own).unwrap();
    std::fs::write(root.join("more"), "[demo]\n more = 1\n").unwrap();
    std::fs::write(
        &home,
        format!(
            "[includeIf \"gitdir:{}/\"]\n path = place\n\
             [includeIf \"onbranch:topic\"]\n path = branch\n",
            repo.display()
        ),
    )
    .unwrap();
    for (name, key) in [("place", "http"), ("branch", "safe")] {
        std::fs::write(root.join(name), format!("[{key}]\n {name} = 1\n")).unwrap();
    }
    let safe = "[safe]\n\tbranch = \"1\"\n";
    let all = format!("[http]\n\tplace = \"1\"\n{safe}");
    for (cwd, network, want) in [
        (&repo, true, all.as_str()),
        (&repo, false, safe),
        (&other, true, ""),
    ] {
        let mut cmd = Command::new("git");
        cmd.env("GIT_CONFIG_GLOBAL", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        let copy = tempfile::tempdir_in(&root).unwrap();
        let copy = copy.path().join("copy");
        write_git_config(&cmd, Some(cwd), &copy, network).unwrap();
        assert_eq!(std::fs::read_to_string(copy).unwrap(), want, "{cwd:?}");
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
    let run = launcher.start("step", &[dir.path()], &[]).unwrap().run(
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

/// hgl-ai#8164: the stdout that is read as data holds nothing else.
#[cfg(feature = "integration")]
#[test]
fn a_commands_data_is_its_stdout_alone() {
    let dir = tempfile::tempdir().unwrap();
    let [data, log] = ["data", "log"].map(|name| dir.path().join(name));
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo out; echo err >&2"]);
    let launch = || Launcher::unrecorded().start("source", &[], &[]).unwrap();
    let (spec, cancel) = (|| CapSpec::new(1 << 30), Cancel::default());
    let run = launch().run_split(&cmd, spec(), &data, &log, &cancel);
    assert_eq!((run.exit, run.error), (Some(0), None));
    let read = |file: &Path| std::fs::read_to_string(file).unwrap();
    assert_eq!(read(&data), "out\n");
    assert!(read(&log).ends_with("err\n") && !read(&log).contains("out"));
    let (run, answer) = launch().run_query(&cmd, spec(), &log, &cancel);
    assert_eq!((run.exit, run.error), (Some(0), None));
    assert_eq!(answer, "out\n");
    assert!(read(&log).ends_with("err\nout\n"));

    // The log keeps a bounded part of the stderr, and the rest holds up nothing.
    let mut long = Command::new("/bin/sh");
    long.args([
        "-c",
        &format!("echo out; head -c {} /dev/zero >&2", PIPED_LOG_BYTES + 5),
    ]);
    let run = launch().run_split(&long, spec(), &data, &log, &cancel);
    assert_eq!((run.exit, run.error), (Some(0), None));
    assert_eq!(read(&data), "out\n");
    assert_eq!(std::fs::metadata(&log).unwrap().len(), PIPED_LOG_BYTES);
}

/// hgl-ai#3134
#[cfg(feature = "integration")]
#[test]
fn a_step_counts_no_cpu_time_of_a_step_beside_it() {
    use std::io::{Read as _, Write as _};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // The idle step holds a pipe open from before the busy one starts
    // until after it has ended.
    let fifos = Command::new("mkfifo")
        .args([root.join("begun"), root.join("end")])
        .status();
    assert!(fifos.unwrap().success());
    // Held open both ways, so no open of a pipe waits for the other side.
    let pipe = |name| {
        let mut open = std::fs::File::options();
        open.read(true).write(true).open(root.join(name)).unwrap()
    };
    let (begun, end) = (pipe("begun"), pipe("end"));
    let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
    let run = |name: &str, body: &str| {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", body]).current_dir(root);
        let log = root.join(format!("{name}.log"));
        let launch = launcher.start(name, &[root], &[])?;
        Ok::<_, std::io::Error>(launch.run(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default()))
    };
    let (idle, busy) = std::thread::scope(|s| {
        let idle = s.spawn(|| {
            let ran = run("idle", "echo >begun; read -r line <end");
            // Also where it failed before its own line: the read below ends.
            (&begun).write_all(b"\n").unwrap();
            ran
        });
        (&begun).read_exact(&mut [0]).unwrap();
        let busy = run("busy", "i=0; while [ $i -lt 800000 ]; do i=$((i+1)); done");
        (&end).write_all(b"\n").unwrap();
        (idle.join().unwrap(), busy)
    });
    let (idle, busy) = (idle.unwrap(), busy.unwrap());
    for r in [&idle, &busy] {
        assert_eq!(r.exit, Some(0), "{r:?}");
    }
    let (idle, busy) = (idle.cpu.unwrap(), busy.cpu.unwrap());
    assert!(idle < busy / 2, "idle {idle:?}, busy {busy:?}");
}

/// hgl-ai#4609: a macOS step writes a pipe. Its log is still whole, however long; a
/// process that the step leaves with the pipe open holds up nothing; and a log that
/// could not be written is an error of a step that passed.
#[cfg(feature = "integration")]
#[test]
fn a_piped_step_has_its_whole_log_and_waits_for_no_descendant() {
    use std::io::{BufRead as _, Write as _};
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    let (never, hold) = fifo(dir.path(), "never");
    let run = |script: &str, log: &Path| {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let launch = Launcher::unrecorded().start("step", &[], &[]).unwrap();
        launch.run_whole(&cmd, CapSpec::new(1 << 30), log, &Cancel::default())
    };
    let long = PIPED_LOG_BYTES + 5;
    let ran = run(&format!("head -c {long} /dev/zero; echo end"), &log);
    assert_eq!((ran.exit, ran.error), (Some(0), None));
    assert_eq!(std::fs::metadata(&log).unwrap().len(), long + 4);

    for left in [format!("read -r _ < '{never}'"), "yes".into()] {
        let ran = run(
            &format!("({left}) & echo out > /dev/fd/1; echo err >&2"),
            &log,
        );
        assert_eq!((ran.exit, ran.error), (Some(0), None), "{left}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("out\n") && text.contains("err\n"), "{left}");
    }
    drop(hold);

    // The log is a pipe that loses its reader once the step runs. The tester's sandbox
    // has no /dev/full. The step writes more than a pipe holds, so the write fails even
    // if a process that another test forks has the reader for a moment.
    let ((lost, reader), (up, held), (go, mut release)) = (
        fifo(dir.path(), "lost"),
        fifo(dir.path(), "up"),
        fifo(dir.path(), "go"),
    );
    let script = format!(
        "echo up > '{up}'; read -r _ < '{go}'; head -c {} /dev/zero",
        2 * PIPE_BYTES
    );
    // A reader alone, opened while the hold lets it: the step's thread takes the hold
    // along, so a step that ends before it says `up` ends the read too.
    let mut says = io::BufReader::new(std::fs::File::open(&up).unwrap());
    let (said, ran) = std::thread::scope(|scope| {
        let step = scope.spawn(|| {
            let _held = held;
            run(&script, Path::new(&lost))
        });
        let mut said = String::new();
        says.read_line(&mut said).unwrap();
        drop(reader);
        release.write_all(b"go\n").unwrap();
        (said, step.join().unwrap())
    });
    assert_eq!((&*said, ran.exit), ("up\n", Some(0)), "{:?}", ran.error);
    let why = ran.error.unwrap();
    assert!(
        why.starts_with(&format!("the log is not whole: {lost}: ")),
        "{why}"
    );
}

/// hgl-ai#3165: a process that the first command left holds up the cleanup after it,
/// until a second command has run.
#[cfg(feature = "integration")]
#[test]
fn a_command_ended_before_the_cleanup_after_it() {
    use std::io::{BufRead as _, Write as _};
    let dir = tempfile::tempdir().unwrap();
    let ((up, _up), (told, held), (go, mut release), (never, _never)) = (
        fifo(dir.path(), "up"),
        fifo(dir.path(), "told"),
        fifo(dir.path(), "go"),
        fifo(dir.path(), "never"),
    );
    // It waits for a child that takes no TERM, so only its own TERM wakes it.
    let left = dir.path().join("left");
    let script = format!(
        "trap '' TERM\nread -r _ < '{never}' & kid=$!\n\
         trap \"echo told > '{told}'; read -r _ < '{go}'; kill -9 $kid; exit\" TERM\n\
         echo up > '{up}'\nwait\n"
    );
    std::fs::write(&left, script).unwrap();
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    let run = |name: &str, script: String| {
        let launch = launcher.start("step", &[dir.path()], &[]).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let log = dir.path().join(name);
        let run = launch.run(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
        assert_eq!((run.exit, &run.error), (Some(0), &None));
        run.ended.unwrap()
    };
    let (first, second) = std::thread::scope(|scope| {
        let step = format!("/bin/sh '{}' & read -r _ < '{up}'", left.display());
        let first = scope.spawn(|| run("first", step));
        let mut line = String::new();
        io::BufReader::new(held).read_line(&mut line).unwrap();
        let second = run("second", "true".into());
        release.write_all(b"go\n").unwrap();
        (first.join().unwrap(), second)
    });
    assert!(first < second, "{first} is not before {second}");
}

#[cfg(feature = "integration")]
#[test]
fn dropping_a_launch_sweeps_its_recorded_session() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let dir = tempfile::tempdir().unwrap();
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
    let mut launch = launcher.start("step", &[dir.path()], &[]).unwrap();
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
    let mut child = command.spawn().unwrap();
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
fn a_gate_whose_owner_is_gone_says_that_it_closed() {
    let mut echo = Command::new("/bin/echo");
    echo.arg("ran");
    let out = gate(&echo).stdin(Stdio::null()).output().unwrap();
    assert_eq!((out.status.code(), &*out.stdout), (Some(125), &b""[..]));
    let (gate, _) = past_gate(&*out.stderr).unwrap();
    assert!(matches!(gate, Gate::Closed), "{out:?}");
}

/// hgl-ai#3219: the gate still waits when the takeover ends it, so it cannot say that it
/// closed.
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn a_gate_that_a_takeover_ends_frees_the_checkout() {
    use std::os::unix::process::ExitStatusExt as _;
    let dir = tempfile::tempdir().unwrap();
    let nonce = new_nonce().unwrap();
    let out = dir.path().join(format!("records/{nonce}.out"));
    std::fs::create_dir(out.parent().unwrap()).unwrap();
    std::fs::write(&out, WAITING).unwrap();
    let report = std::fs::File::options().append(true).open(&out).unwrap();
    let mut gated = gate(&Command::new("/usr/bin/true"));
    gated.stdin(Stdio::piped()).stderr(report);
    // It holds the gate's stdin open.
    let mut child = in_own_session(&mut gated).spawn().unwrap();
    let token = leader_token(child.id()).unwrap();
    let record = left(dir.path(), &nonce, child.id(), Some(token));
    // While the gate lives it can still open.
    let dead = Records::new(dir.path().join("records")).dead().unwrap();
    assert!(!dead[0].finished(None).unwrap());
    drop(dead);
    let [launcher, _] = launchers(dir.path());
    launcher.take_over().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    assert!(!launcher.unsettled() && !record.exists());
}

/// hgl-ai#3219: the builder stays up while its cap is killed.
#[cfg(feature = "integration")]
#[test]
fn a_killed_cap_leaves_its_record_and_the_fence() {
    let dir = tempfile::tempdir().unwrap();
    let [place, other] = ["place", "other"].map(|name| dir.path().join(name));
    std::fs::create_dir(&place).unwrap();
    let records = dir.path().join("records");
    let launcher = Launcher::recorded(records.clone(), Method::Rlimit);
    let run = |script: &str| {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let launch = launcher.start("step", &[&place], &[]).unwrap();
        let log = dir.path().join("log");
        launch.run(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default())
    };
    let kept = launcher.kept_changes().unwrap();
    assert_eq!(run("exit 3").exit, Some(3));
    assert!(!launcher.unsettled() && !kept.has_changed().unwrap());
    // The step's parent is its cap.
    let ran = run("kill -9 $PPID");
    assert!(ran.error.is_some() && ran.exit.is_none(), "{ran:?}");
    assert!(launcher.unsettled() && kept.has_changed().unwrap());
    assert!(launcher.settle(place.to_str()).is_err());
    launcher.settle(other.to_str()).unwrap();
    drop(launcher);
    // So does the next start.
    let next = Launcher::recorded(records, Method::Rlimit);
    assert_eq!(next.take_over().unwrap().dead, 1);
    assert!(next.settle(place.to_str()).is_err());
}

/// hgl-ai#4390
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn a_record_whose_command_is_seen_to_run_is_not_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let nonce = new_nonce().unwrap();
    let record = left(dir.path(), &nonce, std::process::id(), Some(1));
    let [launcher, _] = launchers(dir.path());
    launcher.take_over().unwrap();
    // It ends by itself as its input closes, also if the test fails.
    let mut child = Command::new("cat")
        .env(NONCE_ENV, &nonce)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let why = launcher.set_aside(&nonce).unwrap_err().to_string();
    assert!(why.contains(&format!("process {} ", child.id())), "{why}");
    assert!(record.exists() && launcher.unsettled());
    drop(child.stdin.take());
    child.wait().unwrap();
    launcher.set_aside(&nonce).unwrap();
    assert!(!record.exists() && !launcher.unsettled());
}

#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
#[should_panic(expected = "exit status: 3, stderr: no scope")]
fn a_child_that_ends_before_it_is_up_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let errors = dir.path().join("stderr");
    let mut child = Command::new("/bin/sh")
        .args(["-c", "echo no scope >&2; exit 3"])
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&errors).unwrap())
        .spawn()
        .unwrap();
    says_up(&mut child, &errors);
}

/// hgl-ai#3007: another process can have both the pid and the start token of a cap
/// that ran before the host started again.
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn a_takeover_signals_no_process_that_may_not_be_the_recorded_one() {
    for boot in [Some("before".to_owned()), None] {
        let dir = tempfile::tempdir().unwrap();
        let errors = dir.path().join("stderr");
        let mut other = in_own_session(Command::new("cat").stdin(Stdio::piped()))
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&errors).unwrap())
            .spawn()
            .unwrap();
        // Its answer shows that it is in its own session.
        io::Write::write_all(other.stdin.as_mut().unwrap(), b"up\n").unwrap();
        says_up(&mut other, &errors);
        let token = leader_token(other.id()).unwrap();
        let nonce = new_nonce().unwrap();
        let known = boot.is_some();
        let record = left_in(dir.path(), &nonce, other.id(), Some(token), "p", boot);
        let [launcher, _] = launchers(dir.path());
        assert_eq!(launcher.take_over().unwrap().killed, 0);
        assert_eq!(record.exists(), !known);
        drop(other.stdin.take());
        assert!(other.wait().unwrap().success());
    }
}

/// hgl-ai#3008: a helper that may not be read makes the step's reading unknown, also
/// where no process of the step is its parent.
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn a_detached_helper_that_cannot_be_read_leaves_no_reading() {
    use crate::driver::admission::{live_rss, monotonic};
    use std::io::Read as _;
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let nonce = new_nonce().unwrap();
    // The kernel hides the environment of a program that its user may not read.
    let helper = dir.path().join("cat");
    // Not copied here: a child that another test forks meanwhile would hold the file open
    // for writing until its `exec`, and the helper could not start (ETXTBSY).
    let copied = Command::new("cp").arg("/bin/cat").arg(&helper).status();
    assert!(copied.unwrap().success());
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o111)).unwrap();
    let (hello, end) = (dir.path().join("hello"), dir.path().join("end"));
    std::fs::write(&hello, "x").unwrap();
    let made = Command::new("mkfifo").arg(&end).status().unwrap();
    assert!(made.success());
    let launched = monotonic();
    // The subshell exits, so the helper loses its parent. It runs until `end` closes.
    let mut step = Command::new("/bin/sh")
        .args(["-c", r#"( "$1" "$2" "$3" & ); exec >&-; read -r _"#, "sh"])
        .args([&helper, &hello, &end])
        .env(NONCE_ENV, &nonce)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = step.stdout.take().unwrap();
    out.read_exact(&mut [0]).unwrap();
    let hidden = container::nonce_carriers(&nonce).len() == 1;
    // To a step that started later than all of them, a hidden process is another's.
    let read = |at| live_rss(&[("no nonce", at), (&nonce, at)])[1];
    let readings = (read(launched), read(Duration::MAX));
    drop(std::fs::OpenOptions::new().write(true).open(&end).unwrap());
    out.read_to_end(&mut Vec::new()).unwrap();
    drop(step.stdin.take());
    step.wait().unwrap();
    // Root may read it, and then it counts.
    assert_eq!(readings.0.is_none(), hidden);
    assert!(readings.1.is_some_and(|bytes| bytes > 0));
}

/// hgl-ai#3007: cap starts its step in another session, and the step ignores TERM.
/// What the nonce finds ends. That alone does not free the checkout.
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn a_takeover_ends_a_step_that_outlives_its_cap() {
    for cap_lives in [true, false] {
        let dir = tempfile::Builder::new().prefix("a b").tempdir().unwrap();
        // Of this run alone: the kill looks at every process of the host.
        let nonce = new_nonce().unwrap();
        let (never, _hold) = fifo(dir.path(), "never");
        let step = r#"trap '' TERM; echo up; read -r _ < "$1""#;
        let errors = dir.path().join("stderr");
        let mut cap = Command::new("/bin/sh");
        // It exits on TERM and leaves the step.
        cap.args([
            "-c",
            r#"trap 'exit 143' TERM; setsid sh -c "$1" step "$2" 2>&- & wait"#,
        ])
        .args(["cap", step, &never])
        .env(NONCE_ENV, &nonce)
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&errors).unwrap());
        let mut cap = in_own_session(&mut cap).spawn().unwrap();
        let leader = leader_token(cap.id()).unwrap();
        says_up(&mut cap, &errors);
        if !cap_lives {
            cap.kill().unwrap();
            cap.wait().unwrap();
        }
        let record = left(dir.path(), &nonce, cap.id(), Some(leader));
        assert!(!container::nonce_carriers(&nonce).is_empty());
        // hgl-ai#3008: the real read finds the step.
        let resident = crate::driver::admission::live_rss(&[(&nonce, Duration::MAX)])[0];
        assert_eq!(
            resident.is_some_and(|bytes| bytes > 0),
            cfg!(target_os = "linux")
        );
        let [launcher, _] = launchers(dir.path());
        let survey = launcher.take_over().unwrap();
        let left = container::nonce_carriers(&nonce).len();
        container::kill_carriers(&nonce);
        assert_eq!(left, 0, "cap lives: {cap_lives}, {survey:?}");
        assert!(record.exists() && launcher.settle(None).is_err());
        let _ = cap.wait();
    }
}

/// hgl-ai#3006: this tree's cap, not the stand-in that takes any name.
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn real_cap_accepts_every_profile_that_a_launch_can_name() {
    let program = crate::integration::real_cap();
    let dir = tempfile::tempdir().unwrap();
    let ask = |name: &str| {
        Command::new(&program)
            .args(["cap", "1G", "--profile", name, "--writable"])
            .arg(dir.path())
            .args(["--", "/usr/bin/true"])
            .output()
            .unwrap()
    };
    for profile in Profile::ALL {
        let out = ask(profile.name());
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{}: {why}", profile.name());
    }
    // cap does judge the name: an unknown one is a usage error.
    assert_eq!(ask("unknown").status.code(), Some(2));
}

/// A shell that says that it is up and ends with the FIFO `$1`. It has the FIFO open by
/// then, so the end of the last writer reaches it.
#[cfg(all(feature = "integration", target_os = "linux"))]
const WAIT: &str = r#"exec 3< "$1"; echo up; read -r _ <&3"#;

/// Whether the user manager starts scopes here. Says so where a test is left out.
#[cfg(all(feature = "integration", target_os = "linux"))]
fn scopes_work() -> bool {
    let usable = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .output();
    let usable = usable.is_ok_and(|out| out.status.success());
    if !usable {
        eprintln!("skipped: systemd-run --user --scope is not available here");
    }
    usable
}

/// A scope in `slice` that is up and runs until `fifo` has no writer.
#[cfg(all(feature = "integration", target_os = "linux"))]
fn waits_in(slice: &str, fifo: &str, errors: &Path) -> std::process::Child {
    let mut child = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--slice={slice}"))
        .args(["--", "/bin/sh", "-c", WAIT, "wait", fifo])
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(errors).unwrap())
        .spawn()
        .unwrap();
    says_up(&mut child, errors);
    child
}

/// hgl-ai#3007: with this tree's cap and the kernel's cgroups. The builder is gone and
/// the step has left a process with neither its session nor its environment.
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn real_cap_frees_a_checkout_only_when_its_slice_is_empty() {
    if !scopes_work() {
        return;
    }
    let program = crate::integration::real_cap();
    #[derive(Debug, PartialEq)]
    enum Case {
        Ended,
        /// Something else is in the slice, which cap does not end.
        Survivor,
        CapKilled,
    }
    for case in [Case::Ended, Case::Survivor, Case::CapKilled] {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("place");
        std::fs::create_dir(&place).unwrap();
        let records = dir.path().join("records");
        let (never, hold) = fifo(&place, "never");
        let mut launch = Launcher::recorded(records.clone(), Method::Scope)
            .start("step", &[&place], &[])
            .unwrap();
        let slice = launch.slice().unwrap().to_owned();
        let mut cap = Command::new(&program);
        cap.args(["cap", "1G", "--profile", "build", "--writable"])
            .arg(&place)
            .args(["--", "/bin/sh", "-c"])
            .arg(r#"trap '' TERM; env -i /usr/bin/setsid /bin/sh -c "$1" wait "$2" & wait"#)
            .args(["step", WAIT, &never]);
        let mut cap = launch.tag(&cap);
        let (mut held, _) = launch.recorded.take().unwrap();
        cap.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(held.cap_report().unwrap());
        let mut cap = in_own_session(&mut cap).spawn().unwrap();
        held.set_container(Container::Session {
            sid: Some(cap.id()),
            leader: Some(leader_token(cap.id()).unwrap()),
        })
        .unwrap();
        let record = records.join(format!("{}.json", held.record().nonce));
        // The builder is gone.
        drop((held, launch));
        says_up(&mut cap, &record.with_extension("out"));
        let survivor = (case == Case::Survivor).then(|| {
            let errors = dir.path().join("stderr");
            waits_in(&slice, &never, &errors)
        });
        if case == Case::CapKilled {
            cap.kill().unwrap();
            cap.wait().unwrap();
        }
        let empty = || container::slice_is_empty(Path::new(container::CGROUPS), &slice);
        assert!(!empty().unwrap());
        let next = Launcher::recorded(records, Method::Scope);
        next.take_over().unwrap();
        let _ = cap.wait();
        let report = std::fs::File::open(record.with_extension("out"));
        let result = report.ok().and_then(cap_result);
        let finished = case != Case::CapKilled;
        let freed = case == Case::Ended;
        assert_eq!(
            result,
            finished.then_some(true).filter(|_| !freed),
            "{case:?}"
        );
        assert_eq!(empty().unwrap(), freed, "{case:?}");
        assert_eq!(next.settle(None).is_ok(), freed, "{case:?}");
        assert_eq!(record.exists(), !freed, "{case:?}");
        // What is left reads the end of the FIFO, and ends.
        drop(hold);
        if let Some(mut survivor) = survivor {
            assert!(!survivor.wait().unwrap().success());
            assert!(empty().unwrap());
            next.settle(None).unwrap();
        }
        // The slice is this test's own, with all that is still in it.
        let stopped = Command::new("systemctl")
            .args(["--user", "stop", &slice])
            .env("XDG_RUNTIME_DIR", runtime_dir())
            .status();
        assert!(stopped.unwrap().success());
    }
}

/// hgl-ai#6634: a running step gets another weight, and the start's slice still tells
/// whether it has ended.
#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn a_running_step_changes_its_cpu_weight_inside_the_slice_of_the_start() {
    if !scopes_work() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let launcher = Launcher::recorded(dir.path().join("records"), Method::Scope);
    let start = launcher.recorder.as_ref().unwrap().slice.clone().unwrap();
    let build = format!("{}-build_0.slice", start.strip_suffix(".slice").unwrap());
    let (never, hold) = fifo(dir.path(), "never");
    // Before the slice is there.
    assert!(set_cpu_weight(&build, 100));
    let errors = dir.path().join("stderr");
    let mut step = waits_in(&build, &never, &errors);
    let weight = || {
        let out = Command::new("systemctl")
            .args(["--user", "show", "--property=CPUWeight", "--value", &build])
            .env("XDG_RUNTIME_DIR", runtime_dir())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let root = Path::new(container::CGROUPS);
    let empty = || container::slice_is_empty(root, &start).unwrap();
    assert_eq!(weight(), "100");
    assert!(set_cpu_weight(&start, 400) && set_cpu_weight(&build, 400));
    assert_eq!(weight(), "400");
    assert!(step.try_wait().unwrap().is_none() && !empty());
    drop(hold);
    step.wait().unwrap();
    assert!(empty());
    let settings = settings_dir();
    let names = [start];
    assert_eq!(weighted(&settings, &names).len(), 2);
    stop_slices(&names);
    assert!(weighted(&settings, &names).is_empty());
}
