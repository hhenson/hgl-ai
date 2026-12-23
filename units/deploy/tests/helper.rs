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

/// The old process works on for longer than a step of the helper can take. A failed
/// new version leaves it alone, a switch does not wait for it, the next roll does.
#[test]
fn a_unit_that_hands_over_keeps_its_old_process_until_its_work_has_ended() {
    rehearse("rehearse-hand-over.sh");
}

/// While nothing runs from a pair, its program can be replaced without a roll. Once a
/// slot runs, is enabled or has a job, it cannot.
#[test]
fn a_pair_that_is_not_in_use_takes_a_program_without_a_roll() {
    rehearse("rehearse-place.sh");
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
