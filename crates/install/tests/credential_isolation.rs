//! Exercise the actual credential writer across two mapped Linux UIDs.
#![cfg(all(feature = "integration-tests", target_os = "linux"))]

use hgl_ai_config::install::InstallProfile;
use hgl_ai_install::users::{Registry, Role};
use hgl_ai_install::{Env, RealSystem, users::write_cred};
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

#[test]
fn hub_deploy_checks_a_private_copy_and_restores_the_whole_set() {
    let root = tempfile::tempdir().unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/hub-deploy/rehearse.sh");
    let status = Command::new("podman")
        .current_dir(root.path())
        .args(["unshare", "sh"])
        .arg(script)
        .status()
        .expect("Linux deploy rehearsal needs rootless Podman");
    assert!(status.success(), "hub deploy rehearsal failed: {status}");
}

/// hgl-ai#2371: plan changes nothing, a failed step stops the run and names
/// itself, apply installs every step, and a second apply changes nothing.
#[test]
fn hub_bootstrap_plans_applies_once_and_names_a_failed_step() {
    let root = tempfile::tempdir().unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/hub-deploy/rehearse-bootstrap.sh");
    let output = Command::new("podman")
        .current_dir(root.path())
        .args(["unshare", "sh"])
        .arg(script)
        .output()
        .expect("Linux bootstrap rehearsal needs rootless Podman");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("PASSED hub bootstrap rehearsal"),
        "hub bootstrap rehearsal failed: {}\n{text}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn worker_cannot_read_privileged_credentials() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let env = Env::with_profile(dir.join("config.toml"), InstallProfile::legacy().clone()).unwrap();
    let sys = RealSystem::new(env);
    let mut reg = Registry::default();
    for role in [
        Role::Controller,
        Role::ControllerBridge,
        Role::HostRestart,
        Role::Seat,
    ] {
        let text = reg.issue(role.as_str(), role, false).unwrap();
        write_cred(&sys, &dir.join(role.as_str()), &text).unwrap();
    }
    // Let the second user traverse the directory and stat every file.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711)).unwrap();
    let status = Command::new("podman")
        .current_dir(dir)
        .args([
            "unshare",
            "sh",
            "-ec",
            r#"
            chown 1 seat
            exec unshare --setuid 1 sh -ec '
                test "$(id -u)" = 1
                test "$(stat -c %u:%a seat)" = 1:600
                cat seat >/dev/null
                for file in controller controller-bridge host-restart; do
                    test "$(stat -c %u:%a "$file")" = 0:600
                    if cat "$file" >/dev/null 2>&1; then exit 1; fi
                done
            '
        "#,
        ])
        .status()
        .expect("Linux two-UID check needs rootless Podman");
    assert!(
        status.success(),
        "two-UID credential check failed: {status}"
    );
}

#[path = "support/deploy_deadline.rs"]
mod deploy_deadline;
