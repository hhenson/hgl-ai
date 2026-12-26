#[cfg(feature = "integration")]
#[test]
fn stalled_usage_ledger_does_not_block_supervising_a_running_step() {
    use crate::exec::{Cancel, launch::Launcher};
    let dir = tempfile::tempdir().unwrap();
    let pool = shared_pool(dir.path());
    let client = pool.build().client(|| {});
    let _permit = client.take(10, false).unwrap();
    let launch = Launcher::unrecorded().start("step", &[dir.path()]).unwrap();
    let fifo = dir.path().join("started");
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a NUL-terminated path in this test's directory.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let cancel = Cancel::default();
    // The shell opens the FIFO for writing to announce startup, then
    // waits for input. Keep the ledger locked through cancellation AND reap.
    let _gate = pool.ledger.as_ref().unwrap().gate().unwrap();
    std::thread::scope(|s| {
        let run = s.spawn(|| {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", r#"exec 3>"$1"; read line <"$1""#, "step"])
                .arg(&fifo);
            launch.run_piped(
                &cmd,
                crate::cap::CapSpec::new(1 << 30).with_address_limit(false),
                &dir.path().join("log"),
                &cancel,
            )
        });
        let _started = std::fs::File::open(&fifo).unwrap();
        cancel.cancel();
        let result = run.join().unwrap();
        assert!(result.stopped, "{result:?}");
    });
}
