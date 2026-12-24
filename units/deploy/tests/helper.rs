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
/// slot runs, has a job or is enabled, it cannot.
#[test]
fn a_pair_that_is_not_in_use_takes_a_program_without_a_roll() {
    rehearse("rehearse-idle.sh");
}

/// Deploy's own program, with the helper cut off after each of its commits: the old agent
/// runs again, and nothing is left halfway.
#[test]
fn an_install_of_deploy_itself_that_is_killed_anywhere_leaves_an_agent() {
    cut_off("install", "kill");
}
#[test]
fn an_install_of_deploy_itself_with_a_reboot_anywhere_leaves_an_agent() {
    cut_off("install", "reboot");
}
#[test]
fn a_way_back_that_is_killed_anywhere_leaves_an_agent() {
    cut_off("back", "kill");
}
#[test]
fn a_way_back_with_a_reboot_anywhere_leaves_an_agent() {
    cut_off("back", "reboot");
}

fn cut_off(verb: &str, how: &str) {
    for commit in 1..=4 {
        rehearse_with("rehearse-own.sh", &format!("{verb} {commit} {how}"));
    }
}

fn rehearse(script: &str) {
    rehearse_with(script, "");
}

fn rehearse_with(script: &str, cut: &str) {
    let root = tempfile::tempdir().unwrap();
    let script = std::env::current_dir().unwrap().join("helper").join(script);
    let status = Command::new("podman")
        .current_dir(root.path())
        .env("CUT", cut)
        .args(["unshare", "sh"])
        .arg(&script)
        .status()
        .expect("Linux deploy rehearsal needs rootless Podman");
    assert!(
        status.success(),
        "{} {cut} failed: {status}",
        script.display()
    );
}
