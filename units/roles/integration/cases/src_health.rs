#[tokio::test(start_paused = true)]
async fn health_finishes_the_other_checks_when_a_git_descendant_keeps_the_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    for path in [&started, &dir.path().join("hold")] {
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a live NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }
    let git = dir.path().join("git");
    make_executable(&git);
    std::fs::write(
        &git,
        r#"#!/bin/sh
cd "${0%/*}" || exit 1
/bin/sh -c 'echo $$ >started; read line <hold' &
"#,
    )
    .unwrap();
    let host = limits::HostFile::new();
    let limits = host.roles("help_answer = \"7s\"");
    let probe = git_version(Some(dir.path().as_os_str()), &limits);
    tokio::pin!(probe);
    assert!(futures::poll!(&mut probe).is_pending());
    // The descendant has inherited both pipes. Keep the clock paused through
    // this rendezvous, then return to real process events for the reap.
    let pid = std::fs::read_to_string(started)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::advance(std::time::Duration::from_secs(7)).await;
    tokio::time::resume();
    let result = probe.await;
    assert!(!hgl_ai_kit::adaptor::proc::alive(pid));
    let checks = checks_with(Some(&host.file), |_| None, |_| result);
    assert_eq!(checks[0].level, Level::Fail);
    assert!(checks[0].detail.contains("help_answer is 7s"), "{checks:?}");
    assert_eq!(checks[1].name, "settings");
    assert_eq!(checks[2].name, "tools");
}
