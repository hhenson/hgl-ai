#[cfg(all(test, feature = "integration"))]
#[test]
fn a_parent_changed_after_the_check_does_not_redirect_a_grant() {
    use super::Profile;
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for tree in ["checked", "other"] {
        for name in ["read", "write"] {
            fs::create_dir_all(root.join(tree).join(name)).unwrap();
            fs::write(root.join(tree).join(name).join("file"), tree).unwrap();
        }
    }
    let program = Path::new("/bin/sh");
    let writable = [root.join("checked/write")];
    let opts = LaunchOptions::new(Profile::Build, &writable, program, &[])
        .unwrap()
        .readable(&[root.join("checked/read")])
        .unwrap();
    fs::rename(root.join("checked"), root.join("moved")).unwrap();
    fs::rename(root.join("other"), root.join("checked")).unwrap();
    let rules = Rules::new(&opts, program).unwrap();
    let mut cmd = Command::new(program);
    cmd.current_dir("/").arg("-ec").arg(
        r#"cd "$1"
        cat moved/read/file moved/write/file
        echo ok > moved/write/new
        if cat checked/read/file 2>/dev/null; then exit 11; fi
        if (echo no > checked/write/new) 2>/dev/null; then exit 12; fi"#,
    );
    cmd.arg("sh").arg(&root);
    let filter = filter::sockets(Sockets::Network).unwrap();
    let fd = rules.fd.as_raw_fd();
    // SAFETY: only raw system calls in the child. `rules` outlives it.
    unsafe {
        cmd.pre_exec(move || restrict(fd, None, &filter));
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"checkedchecked");
}
