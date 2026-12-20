//! Exercise the actual deployment helper across two mapped Linux UIDs.
#![cfg(all(feature = "integration", target_os = "linux"))]

use std::process::Command;

#[test]
fn hub_deploy_checks_a_private_copy_and_restores_the_whole_set() {
    let root = tempfile::tempdir().unwrap();
    let script = std::env::current_dir().unwrap().join("helper/rehearse.sh");
    let status = Command::new("podman")
        .current_dir(root.path())
        .args(["unshare", "sh"])
        .arg(script)
        .status()
        .expect("Linux deploy rehearsal needs rootless Podman");
    assert!(status.success(), "hub deploy rehearsal failed: {status}");
}
