#[test]
fn a_stalled_startup_helper_is_killed_and_reaped() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    // The child holds stdout open. Supply an expired deadline without waiting
    // for real time to pass or relying on how soon the child gets scheduled.
    let mut child = Command::new("/bin/sh")
        .args(["-c", "kill -STOP $$"])
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let err = collect(&mut child, 1024, Instant::now()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    let status = child.try_wait().unwrap().expect("helper still running");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}
