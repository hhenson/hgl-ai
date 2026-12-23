//! Exercise the actual deployment helper across two mapped Linux UIDs.
#![cfg(all(feature = "integration", target_os = "linux"))]

use std::process::Command;

#[test]
fn hub_deploy_checks_a_private_copy_and_restores_the_whole_set() {
    rehearse("rehearse.sh");
}

#[test]
fn a_drain_cut_off_at_any_step_can_be_abandoned() {
    rehearse("rehearse-pair.sh");
}

/// Two rolls, a failed one, a cut-off switch and a restart in a real user manager,
/// then the same two labels in a scripted system and user manager.
#[test]
fn a_user_pair_rolls_in_the_manager_of_its_own_login_and_in_no_other() {
    rehearse("rehearse-user.sh");
}

fn rehearse(script: &str) {
    let root = tempfile::tempdir().unwrap();
    let script = std::env::current_dir().unwrap().join("helper").join(script);
    let status = Command::new("podman")
        .current_dir(root.path())
        .args(["unshare", "sh"])
        .arg(&script)
        .status()
        .expect("Linux deploy rehearsal needs rootless Podman");
    assert!(status.success(), "{} failed: {status}", script.display());
}
