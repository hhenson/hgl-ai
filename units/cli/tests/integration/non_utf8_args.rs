#[cfg(unix)]
#[test]
fn a_cap_child_argument_that_is_not_utf8_still_runs() {
    use std::os::unix::ffi::OsStrExt as _;
    let arg = std::ffi::OsStr::from_bytes(b"a\xffb");
    let dir = tempfile::tempdir().unwrap();
    let cap = super::install(dir.path(), "cap", &["cap"]);
    super::script(
        &cap,
        r#"shift 5
exec "$@""#,
    );
    let out = super::cli(dir.path())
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
