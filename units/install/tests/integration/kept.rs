//! What root keeps for the hub of one home, beside another home of the same host
//! (hgl-ai#4054). In a mount namespace of rootless podman this user is root, and `/etc` is
//! the test's own. A module of its own: Podman cannot start in the profile that the tester
//! gives a step (hgl-ai#3921), so `tests.toml` leaves it out.
use super::*;

/// The built program, where root's directory is under `etc`.
fn run_beside(f: &Fixture, etc: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new("podman")
        .args(["unshare", "unshare", "--mount", "sh", "-ec"])
        .arg(
            r#"mount --bind "$1" /etc
            home=$2 program=$3
            shift 3
            exec env -i HOME="$home" PATH=/usr/bin:/bin "$program" "$@""#,
        )
        .arg("sh")
        .args([etc, &f.home, &binary().canonicalize().unwrap()])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("a file that root keeps needs rootless Podman");
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

#[test]
fn a_key_that_root_keeps_is_for_the_hub_of_one_home() {
    let f = Fixture::new();
    let stage = f.stage("bridge", "#!/bin/sh\n[ \"$#\" = 0 ]\n");
    let etc = f.home.join("etc");
    let by_root = etc.join("hgl-v3");
    for dir in [&etc, &by_root] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let me = format!("{}:x:0:0::{}:/bin/sh\n", f.user, f.home.display());
    fs::write(etc.join("passwd"), me).unwrap();
    let key = Credential::generate("console").unwrap().public_key();
    let keep = |home: &Path| {
        let file = by_root.join("console-key.toml");
        let home = home.display();
        let text = format!("account = \"other\"\nhome = \"{home}\"\nkey = \"{key}\"\n");
        fs::write(&file, text).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    };
    let staged = || run_beside(&f, &etc, &["install", "stage"], &stage);

    // For this home, the kept key is the console's, and the hub here has another one.
    keep(&f.home);
    let out = staged();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the kept file was not read");
    assert!(said.contains("hub grants differ from contracts"), "{said}");

    // For another home, it is nothing to this one.
    keep(Path::new("/home/other"));
    ok(&staged());
}
