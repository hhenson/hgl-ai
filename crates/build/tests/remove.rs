//! The POSIX remote's removal script, run by a real shell: integration tier only
//! (hgl-ai#305).

#![cfg(all(unix, feature = "integration-tests"))]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};

use hgl_ai_build::exec::ssh::Dialect;

fn mode(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

fn mode_of(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn remove(p: &Path) -> Output {
    Command::new("sh")
        .arg("-c")
        .arg(Dialect::Posix.remove(p.to_str().unwrap()))
        .output()
        .unwrap()
}

/// hgl-ai#1594, hgl-ai#1707: a tree a test left read-only is removed, with no mode changed
/// through a link; what still cannot be removed is named on stderr.
#[test]
fn a_read_only_tree_is_removed_and_a_refusal_is_reported() {
    let fixture = tempfile::tempdir().unwrap();
    let outside = fixture.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), "").unwrap();
    mode(&outside, 0o555);
    let jobs = fixture.path().join("jobs");
    let job = jobs.join("a job's");
    let layer = job.join("storage/overlay/layer");
    std::fs::create_dir_all(&layer).unwrap();
    std::fs::write(layer.join("file"), "").unwrap();
    std::os::unix::fs::symlink(&outside, layer.join("link")).unwrap();
    mode(&layer, 0o555);
    mode(layer.parent().unwrap(), 0o000);

    // Its parent is not the job's: the job directory itself stays, and is named.
    mode(&jobs, 0o555);
    let refused = remove(&job);
    mode(&jobs, 0o755);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && stderr.contains("a job"),
        "{stderr}"
    );

    let removed = remove(&job);
    assert!(removed.status.success(), "{removed:?}");
    assert!(!job.exists());
    assert_eq!(mode_of(&outside), 0o555);
    assert!(outside.join("kept").is_file());
    mode(&outside, 0o755);

    // An absent path, and a link to a directory, which goes as the link.
    assert!(remove(&job).status.success());
    let link = fixture.path().join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    assert!(remove(&link).status.success());
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(outside.join("kept").is_file());
}
