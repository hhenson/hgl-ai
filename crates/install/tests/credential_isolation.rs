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
    // The deploy scripts sync each file. On a private tmpfs that never waits
    // for the disk (hgl-ai#3127). It goes with its mount namespace.
    let status = Command::new("podman")
        .current_dir(root.path())
        .args(["unshare", "unshare", "--mount", "sh", "-ec"])
        .arg(r#"mount -t tmpfs -o mode=0755 tmpfs .; cd "$PWD"; exec sh "$1""#)
        .arg("sh")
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
    // The landing configuration the bootstrap leaves: valid, hgl-ai listed and
    // gated with every runner off, and the lander's Forge credential in place.
    let landing = root.path().join("etc/hgl-ai/landing.toml");
    let cfg = hgl_ai_config::Config::load(&landing).expect("the bootstrap's landing.toml loads");
    cfg.validate()
        .expect("the bootstrap's landing.toml is valid");
    assert!(cfg.github.repos.iter().any(|r| r == "hgl-ai"));
    let gate = &cfg.github.gate["hgl-ai"];
    assert!(!gate.lander_serves && !gate.train && !gate.coordinator_lands);
    // The lander serves only Forgejo: hgl-ai resolves to the Forgejo profile, not
    // the legacy GitHub route its preflight refuses, and the install targets it.
    let repo = cfg.resolve_forge_repo("hgl-ai").expect("hgl-ai resolves");
    assert_eq!(repo.provider, hgl_ai_config::ForgeProvider::Forgejo);
    assert!(!repo.legacy_github && repo.profile_id == "work");
    let forge = cfg
        .resolve_forge_install()
        .expect("forge_install resolves")
        .expect("forge_install is present");
    assert_eq!(forge.profile.as_deref(), Some("work"));
    assert_eq!(forge.repos, ["hgl-ai"]);
    let credential = forge.credential.expect("the lander's Forge credential");
    assert_eq!(credential.role, hgl_ai_config::ForgeRole::Lander);
    assert!(credential.file.ends_with("/.config/forge.token"));
    assert!(forge.backup.is_some() && forge.attestation_key.is_some());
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
