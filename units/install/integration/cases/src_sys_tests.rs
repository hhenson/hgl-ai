#[cfg(feature = "integration")]
#[test]
fn exec_input_stops_a_command_at_its_own_time_limit() {
    let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("limit").unwrap();
    let input = dir.path().join("input");
    let name = std::ffi::CString::new(input.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo reads one live NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    // It waits for a writer that never comes, so only the limit ends it.
    let wait = Cmd::new("cat").arg(input.display().to_string());
    let o = RealSystem.run(&wait.time_limit(Some(Duration::ZERO)));
    assert_eq!(o.unwrap(), Output::expired());
    let o = RealSystem.run(&Cmd::new("cat").time_limit(None)).unwrap();
    assert!(o.ok() && !o.timed_out);
}

#[cfg(feature = "integration")]
#[test]
fn stderr_is_kept_in_part_and_only_where_it_is_asked_for() {
    let say = Cmd::new("sh").args(["-c", "echo why >&2; echo out; exit 3"]);
    assert_eq!(RealSystem.run(&say).unwrap().stderr, "");
    let out = RealSystem.run(&say.keep_stderr()).unwrap();
    assert_eq!(
        (out.code, &*out.stdout, &*out.stderr),
        (Some(3), "out\n", "why\n")
    );
    // More than a pipe holds ends the command all the same.
    let much = Cmd::new("sh").args(["-c", "head -c 1048576 /dev/zero >&2; echo out"]);
    let out = RealSystem.run(&much.keep_stderr()).unwrap();
    assert!(out.ok() && out.stdout == "out\n");
    assert_eq!(out.stderr.len() as u64, STDERR_KEPT);
}

#[cfg(feature = "integration")]
#[test]
fn exec_input() {
    let child = Cmd::new("sh").args(["-c", "printf ab; exec 1>&-; exit 7"]);
    assert_eq!(RealSystem.run(&child).unwrap().code, Some(7));
    assert!(RealSystem.run(&child.bounded_output(1)).is_err());
    let cat = Cmd::new("cat");
    assert_eq!(RealSystem.run(&cat).unwrap().stdout, "");
    let o = RealSystem.run(&cat.clone().secret("s3cret\n")).unwrap();
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "s3cret\n"));
    let c = cat.clone().secret("s3cret");
    assert!(!format!("{c:?} {c}").contains("s3cret"), "{c:?}");
    // A command that does not read it still ends.
    let o = RealSystem
        .run(&Cmd::new("true").secret(vec![b'x'; 1 << 20]))
        .unwrap();
    assert!(o.ok());
    let o = RealSystem
        .run(
            &Cmd::new("sh")
                .args(["-c", "[ -t 0 ] || echo no"])
                .terminal(),
        )
        .unwrap();
    let tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    assert_eq!(o.stdout, if tty { "" } else { "no\n" });
}
