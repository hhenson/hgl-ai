//! The cases of `mac/test.sh`: the bootstrap against doubles, in a directory of its own.
use super::*;

/// What the script reads beside itself.
const FILES: [(&str, &str); 4] = [
    ("README.md", include_str!("../../mac/README.md")),
    ("bootstrap.sh", include_str!("../../mac/bootstrap.sh")),
    ("doubles.sh", include_str!("../../mac/doubles.sh")),
    ("test.sh", include_str!("../../mac/test.sh")),
];

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "the bootstrap needs the system tools of macOS"
)]
fn mac_bootstrap_passes_the_cases_of_its_script() {
    let dir = OwnedDir::new("mac-bootstrap").unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (name, text) in FILES {
        write(&root.join(name), text);
    }
    let out = Command::new("/bin/sh")
        .current_dir(&root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TMPDIR", &root)
        .arg("test.sh")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.lines().any(|line| line.starts_with("PASS ")),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
