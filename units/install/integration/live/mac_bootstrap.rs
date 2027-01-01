//! The cases of `mac/test.sh`: the bootstrap against doubles, in a directory of its own.
use super::*;

/// What the script reads beside itself.
const FILES: [(&str, &str); 4] = [
    ("README.md", include_str!("../../mac/README.md")),
    ("bootstrap.sh", include_str!("../../mac/bootstrap.sh")),
    ("doubles.sh", include_str!("../../mac/doubles.sh")),
    ("test.sh", include_str!("../../mac/test.sh")),
];

/// Where the fixture goes: `tmp`, or the system's own where the bootstrap refuses a
/// character of it (`absolute` there).
fn fixture_base(tmp: &Path) -> &Path {
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"_./-".contains(b);
    if tmp.as_os_str().as_encoded_bytes().iter().all(plain) {
        tmp
    } else {
        Path::new("/private/tmp")
    }
}

#[test]
fn mac_bootstrap_fixture_keeps_to_the_paths_that_the_script_takes() {
    for (tmp, base) in [
        ("/private/var/folders/a_b/T", "/private/var/folders/a_b/T"),
        ("/Volumes/My Disk/tmp", "/private/tmp"),
        ("/srv/repo#1-tmp", "/private/tmp"),
    ] {
        assert_eq!(fixture_base(Path::new(tmp)), Path::new(base));
    }
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "the bootstrap needs the system tools of macOS"
)]
fn mac_bootstrap_passes_the_cases_of_its_script() {
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    // An absolute prefix takes the place of TMPDIR.
    let prefix = fixture_base(&tmp).join("mac-bootstrap");
    let dir = OwnedDir::new(prefix.to_str().unwrap()).unwrap();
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
