//! What a printed install script runs from the binary: the lock a macOS one runs under
//! (`hgl-ai __install-lock DIR`, hgl-ai#1449) and the wait for the hub (hgl-ai#1507).

#![cfg(all(unix, feature = "integration-tests"))]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// `sh -eu` under `dir`'s lock, reading `script` as an install's heredoc does.
fn start(dir: &Path, script: &str) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .arg("__install-lock")
        .arg(dir)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refused lock ends the process without reading.
    let _ = child.stdin.take().unwrap().write_all(script.as_bytes());
    child
}

#[test]
fn the_script_holds_the_lock_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = start(
        dir.path(),
        "echo held\nwhile [ ! -e go ]; do sleep 0.05; done\n",
    );
    let mut line = String::new();
    BufReader::new(first.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "held\n");

    let refused = start(dir.path(), "echo ran\n").wait_with_output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(refused.stdout.is_empty(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("another service install is active"),
        "{refused:?}"
    );

    std::fs::write(dir.path().join("go"), "").unwrap();
    assert!(first.wait().unwrap().success());
    let after = start(dir.path(), "echo ran\n").wait_with_output().unwrap();
    assert_eq!(after.stdout, b"ran\n", "{after:?}");
}

#[test]
fn a_failed_command_or_unset_variable_ends_the_script() {
    let dir = tempfile::tempdir().unwrap();
    for script in ["false\necho on\n", "echo \"$unset_here\"\necho on\n"] {
        let output = start(dir.path(), script).wait_with_output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }
}

/// The printed wait step, then a stand-in for provisioning; the hub is a TCP listener.
fn wait_then_provision(port: u16, timeout: &str) -> Command {
    let exe = Path::new(env!("CARGO_BIN_EXE_hgl-ai"));
    let step = hgl_ai_install::system::hub_wait_step(exe, "127.0.0.1", port);
    let step = step.replace("--timeout 60", timeout);
    let mut sh = Command::new("sh");
    sh.args(["-c", &format!("{step}\necho provisioned")]);
    sh
}

#[test]
fn the_printed_wait_holds_provisioning_until_the_hub_listens() {
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let child = wait_then_provision(port, "--timeout 60")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let began = Instant::now();
    let _hub = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"provisioned\n");
    assert!(began.elapsed() < Duration::from_secs(30));
}

#[test]
fn the_printed_wait_stops_the_script_when_no_hub_answers() {
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let out = wait_then_provision(port, "--timeout 1").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("did not answer"), "{err}");
}
