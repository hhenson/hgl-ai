/// The test starts itself in a profile that hides the locks, as cap's does. A
/// builder's own sandbox allows no second one: there it checks nothing.
#[cfg(all(target_os = "macos", feature = "integration"))]
#[test]
fn seatbelt_keeps_a_turn_from_the_lock_beside() {
    const LOGIN: &str = "SEAT_AGY_TEST_KEPT_OUT";
    let b = Binding::from_value(&json!({
        "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
        "number": 2,
    }))
    .unwrap();
    if let Some(login) = std::env::var_os(LOGIN) {
        assert!(lock_beside(Path::new(&login), &b).unwrap().is_none());
        return;
    }
    if crate::agy::command::seatbelt() {
        eprintln!("skipped: already in a sandbox");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let login = tmp.path().canonicalize().unwrap();
    assert!(lock_beside(&login, &b).unwrap().is_some());
    let name = std::thread::current().name().unwrap().to_owned();
    let ran = std::process::Command::new("/usr/bin/sandbox-exec")
        .args([
            "-D",
            &format!("LOCKS={}", login.join("sessions/.locks").display()),
        ])
        .args([
            "-p",
            "(version 1)(allow default)(deny file* (subpath (param \"LOCKS\")))",
        ])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", &name])
        .env(LOGIN, &login)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stdout);
    let why = String::from_utf8_lossy(&ran.stderr);
    assert!(
        ran.status.success() && said.contains("1 passed"),
        "{said}{why}"
    );
}
