//! The POSIX remote's removal script, run by a real shell: integration tier only
//! (hgl-ai#305).

#![cfg(all(unix, feature = "integration-tests"))]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hgl_ai_build::exec::ssh::Dialect;

struct RestoreMode(PathBuf);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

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
    let _restore_outside = RestoreMode(outside.clone());
    let jobs = fixture.path().join("jobs");
    let job = jobs.join("a job's");
    let layer = job.join("storage/overlay/layer");
    std::fs::create_dir_all(&layer).unwrap();
    std::fs::write(layer.join("file"), "").unwrap();
    std::os::unix::fs::symlink(&outside, layer.join("link")).unwrap();
    mode(&layer, 0o555);
    mode(layer.parent().unwrap(), 0o500);

    // Its parent is not the job's: the job directory itself stays, and is named.
    mode(&jobs, 0o555);
    let restore_jobs = RestoreMode(jobs.clone());
    let refused = remove(&job);
    drop(restore_jobs);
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

/// r25 on #1851: a surviving job process puts a link to a directory outside where a
/// directory was, just before the shell enters it. Nothing outside changes. The `cd`
/// function stands in for that process.
#[test]
fn a_directory_swapped_for_a_link_changes_nothing_outside() {
    let fixture = tempfile::tempdir().unwrap();
    let outside = fixture.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    mode(&outside, 0o555);
    let _restore_outside = RestoreMode(outside.clone());
    let job = fixture.path().join("job");
    let locked = job.join("locked");
    std::fs::create_dir_all(locked.join("swap")).unwrap();
    std::fs::write(locked.join("swap/file"), "").unwrap();
    mode(&locked.join("swap"), 0o555);
    mode(&locked, 0o555);

    let swap = "cd() { case \"$3\" in ./swap) mv swap moved && ln -s \"$OUTSIDE\" swap;; esac; command cd \"$@\"; }\n";
    let out = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "{swap}{}",
            Dialect::Posix.remove(job.to_str().unwrap())
        ))
        .env("OUTSIDE", &outside)
        .output()
        .unwrap();
    assert!(
        std::fs::symlink_metadata(locked.join("moved")).is_ok(),
        "the swap happened: {out:?}"
    );
    assert_eq!(mode_of(&outside), 0o555, "{out:?}");

    // The next pass, unhindered, removes what the swap left.
    assert!(remove(&job).status.success());
    assert!(!job.exists());
    assert_eq!(mode_of(&outside), 0o555);
    mode(&outside, 0o755);
}
