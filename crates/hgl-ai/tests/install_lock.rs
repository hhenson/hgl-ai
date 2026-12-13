//! What a printed install script runs from the binary: the lock a macOS one runs under
//! (`hgl-ai __install-lock DIR`, hgl-ai#1449) and the wait for the hub (hgl-ai#1507).

#![cfg(all(unix, feature = "integration-tests"))]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use hgl_ai_install::Cmd;
use tokio::net::TcpSocket;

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

/// A port that refuses connections until it listens, and a server account under `dir`
/// whose configuration names it.
fn quiet_hub(dir: &Path) -> TcpSocket {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    let config = format!(
        "host = \"hub\"\n[hub]\nurl = \"nats://127.0.0.1:{port}\"\ntoken_file = \"unused\"\n"
    );
    std::fs::write(dir.join("config.toml"), config).unwrap();
    socket
}

/// The printed wait step, then a stand-in for provisioning that fails unless the hub's
/// `up` marker exists. `sudo` drops its `-u USER`.
fn wait_then_provision(dir: &Path, timeout: &str) -> Command {
    let server = Cmd::new("-u").args([
        "server",
        "env",
        "-i",
        &format!("HOME={}", dir.display()),
        &format!("HGL_AI_CONFIG={}", dir.join("config.toml").display()),
        &format!("{}=1", hgl_ai_config::install::TEST_BUNDLED_PROFILE),
        env!("CARGO_BIN_EXE_hgl-ai"),
    ]);
    let step = hgl_ai_install::system::hub_wait_step(server);
    let step = step.replace("--timeout 60", timeout);
    let mut sh = Command::new("sh");
    sh.current_dir(dir).args([
        "-c",
        &format!("sudo() {{ shift 2; \"$@\"; }}\n{step}\n[ -e up ] && echo provisioned"),
    ]);
    sh
}

#[tokio::test]
async fn the_printed_wait_holds_provisioning_until_the_hub_listens() {
    let dir = tempfile::tempdir().unwrap();
    let socket = quiet_hub(dir.path());
    let child = wait_then_provision(dir.path(), "--timeout 60")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    // Before `listen`, so no connection can succeed while the marker is absent.
    std::fs::write(dir.path().join("up"), "").unwrap();
    let _hub = socket.listen(16).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"provisioned\n");
}

#[test]
fn the_printed_wait_stops_the_script_when_no_hub_answers() {
    let dir = tempfile::tempdir().unwrap();
    let _socket = quiet_hub(dir.path());
    std::fs::write(dir.path().join("up"), "").unwrap();
    let out = wait_then_provision(dir.path(), "--timeout 1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("did not answer"), "{err}");
}
