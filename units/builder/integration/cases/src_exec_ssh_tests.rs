/// hgl-ai#1532: a direct connection has no master of this process. A check must not
/// read that as a drop: it left a healthy remote down every heartbeat, and a job
/// preparation landing in the gap was refused as unreachable.
#[test]
#[cfg(feature = "integration")]
fn a_direct_connection_stays_reachable_across_checks() {
    let tmp = tempfile::Builder::new().prefix("hbd").tempdir().unwrap();
    let state = tmp.path().join("remote");
    std::fs::create_dir_all(&state).unwrap();
    let fake = Path::new("tests/support/fake-ssh").canonicalize().unwrap();
    let conn = Conn::direct(
        "r1",
        state.to_str().unwrap(),
        fake,
        tmp.path(),
        Dialect::Posix,
    )
    .unwrap();
    assert!(conn.check(), "the remote answers");
    let generation = conn.generation();
    for _ in 0..5 {
        assert!(conn.check(), "the remote answers again");
        assert!(
            conn.is_reachable(),
            "a check marked a healthy connection down"
        );
        assert_eq!(conn.generation(), generation, "a check counted a drop");
    }
}

#[cfg(feature = "integration")]
#[test]
fn a_stop_ends_a_windows_fence_that_does_not_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let ssh = hanging(tmp.path(), "powershell-hangs");
    let cancel = Cancel::default();
    let (started, out) = crate::integration::during(
        &tmp.path().join("started"),
        || ssh.exec_until("git", &[], None, ("exit 0", None), GIT_TIMEOUT, &cancel),
        |_| cancel.cancel(),
    );
    assert!(started.starts_with("powershell-hangs "), "{started}");
    assert_stopped_with_its_fence_pending(&ssh, out);
}

/// The step's time runs out in a command of its setup: that is no word on the remote.
#[cfg(feature = "integration")]
#[test]
fn the_end_of_a_steps_time_ends_a_setup_command_and_names_the_time() {
    let tmp = tempfile::tempdir().unwrap();
    let ssh = hanging(tmp.path(), "powershell-hangs");
    let generation = ssh.conn().generation();
    let run_out = AtomicBool::new(false);
    let until = Until {
        run_out: Some(&run_out),
        ..Until::default()
    };
    let (started, out) = crate::integration::during(
        &tmp.path().join("started"),
        || ssh.exec_raw("powershell", None, GIT_TIMEOUT, None, until),
        |_| run_out.store(true, Ordering::SeqCst),
    );
    assert!(started.starts_with("powershell-hangs "), "{started}");
    let run = not_set_up(out.unwrap_err(), until);
    assert!(run.limit == Some("time") && !run.unreachable, "{run:?}");
    assert_eq!(ssh.conn().generation(), generation);
}

/// The setup is done in time, and the time runs out before the launch.
#[cfg(feature = "integration")]
#[test]
fn a_step_whose_time_runs_out_before_its_launch_does_not_start() {
    let (cancel, run_out) = (Cancel::default(), AtomicBool::new(false));
    let hour = Duration::from_secs(3600);
    let until = Until {
        deadline: Instant::now().checked_add(hour),
        run_out: Some(&run_out),
        ..Until::stop(&cancel)
    };
    let launch = || launch_in_time(&cancel, until, 2 * hour, |time| Ok((time, || ())));
    // In time, the command gets what is left, and not the step's whole time.
    let (time, _hook) = launch().unwrap();
    assert!(time <= hour, "{time:?}");
    until.check().unwrap();
    run_out.store(true, Ordering::SeqCst);
    let run = launch().err().expect("it started");
    assert!(run.limit == Some("time") && !run.stopped, "{run:?}");
    assert!(run.launched.is_none() && run.exit.is_none() && run.error.is_none());
    cancel.cancel();
    let run = launch().err().expect("it started");
    assert!(run.stopped && run.limit.is_none(), "{run:?}");
}

/// ssh failed, and the question whether the remote still answers hangs.
#[cfg(feature = "integration")]
#[test]
fn a_stop_ends_the_question_whether_the_remote_answers() {
    let tmp = tempfile::tempdir().unwrap();
    let ssh = hanging(tmp.path(), "answer-hangs");
    let generation = ssh.conn().generation();
    let cancel = Cancel::default();
    let until = Until::stop(&cancel);
    let (started, out) = crate::integration::during(
        &tmp.path().join("started"),
        || ssh.exec_raw("exit 255", None, GIT_TIMEOUT, None, until),
        |_| cancel.cancel(),
    );
    assert!(started.starts_with("answer-hangs "), "{started}");
    assert!(
        matches!(&out, Err(HostError::Failed(why)) if why == "stopped"),
        "{out:?}"
    );
    assert_eq!(ssh.conn().generation(), generation);
}

#[cfg(feature = "integration")]
#[test]
fn a_stop_ends_the_wait_for_output_that_a_descendant_holds_open() {
    let tmp = tempfile::tempdir().unwrap();
    for name in ["gone", "never"] {
        crate::integration::mkfifo(&tmp.path().join(name));
    }
    // The program alone writes to `gone`, so `cat` ends when it does.
    let script = "sh -c 'cat gone; echo $$ > started; read -r _ < never' & exec 3> gone";
    let mut program = Command::new("sh");
    program.args(["-c", script]).current_dir(tmp.path());
    let stop = AtomicBool::new(false);
    let (holder, status) = crate::integration::during(
        &tmp.path().join("started"),
        || {
            let ended = || stop.load(Ordering::SeqCst);
            let run = run_with_timeout(program, None, GIT_TIMEOUT, 4096, false, ended);
            run.unwrap().status
        },
        |_| stop.store(true, Ordering::SeqCst),
    );
    let killed = Command::new("kill").args(["-KILL", &holder]).status();
    assert!(killed.unwrap().success(), "{holder}");
    assert_eq!(status, None);
}

/// The commands that `hangs` names say so in the pipe `started`, and do not end.
#[cfg(feature = "integration")]
fn hanging(state: &Path, hangs: &str) -> Ssh {
    std::fs::write(state.join(hangs), "").unwrap();
    crate::integration::mkfifo(&state.join("never"));
    let program = Path::new("tests/support/session-ssh");
    windows(program.canonicalize().unwrap(), state)
}
