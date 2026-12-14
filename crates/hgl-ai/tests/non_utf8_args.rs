//! The GitHub call counts label the process from its parsed command (hgl-ai#753); an
//! argument that is not UTF-8 must not stop a command that does not read it as text.

#![cfg(feature = "integration-tests")]

#[cfg(unix)]
#[test]
fn a_cap_child_argument_that_is_not_utf8_still_runs() {
    use std::os::unix::ffi::OsStrExt as _;
    let arg = std::ffi::OsStr::from_bytes(b"a\xffb");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .args(["cap", "1G", "--time", "20s", "--", "/bin/echo"])
        .arg(arg)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"a\xffb\n");
}
