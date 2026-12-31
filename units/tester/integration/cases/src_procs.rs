#[test]
fn process_rejects_identity_sample_from_reused_pid() {
    use std::process::{Command, Stdio};

    let mut child = Command::new("sh")
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let process = Process::open(child.id());
    // Waiting closes stdin and reaps the child, making its PID eligible for reuse.
    child.wait().unwrap();
    let process = process.unwrap();

    // Supply replacement data without depending on the kernel to recycle a specific PID.
    let result = process.read_checked(|pid| {
        assert_eq!(pid, child.id());
        Ok(Identity {
            exe: PathBuf::from("replacement"),
            args: Vec::new(),
        })
    });
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::ESRCH));
    assert_eq!(
        process.signal(0).unwrap_err().raw_os_error(),
        Some(libc::ESRCH)
    );
}
