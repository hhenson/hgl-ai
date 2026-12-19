//! Argument rejection happens before either install path writes anything.

#![cfg(feature = "integration-tests")]

use std::process::Command;

#[test]
fn console_user_requires_console_url_before_install_writes() {
    for args in [
        &["--same-user", "--no-services"][..],
        &["--print-root-steps"][..],
    ] {
        for existing in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let config = home.path().join("config.toml");
            let original = "host = 'hub'\n[console]\nlisten = '127.0.0.1:8443'\nurl = 'https://console.example.com'\n";
            if existing {
                std::fs::write(&config, original).unwrap();
            }
            let output = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
                .args(["server", "install", "--console-user", "owner@example.com"])
                .args(args)
                .env_clear()
                .env("HOME", home.path())
                .env("HGL_AI_CONFIG", &config)
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("--console-url"));
            assert_eq!(
                std::fs::read_dir(home.path()).unwrap().count(),
                usize::from(existing)
            );
            if existing {
                assert_eq!(std::fs::read_to_string(config).unwrap(), original);
            }
        }
    }
}

/// hgl-ai#2371: the hub bootstrap installs the lander unit a system install
/// writes, from the same renderer, and the flag changes nothing.
#[cfg(target_os = "linux")]
#[test]
fn print_lander_unit_renders_the_system_install_unit_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .args(["server", "install", "--print-lander-unit"])
        .env_clear()
        // A fixture's bundled profile, when the test runs under one.
        .envs(std::env::vars_os().filter(|(k, _)| k == "HGL_AI_TEST_BUNDLED_PROFILE"))
        .env("HOME", home.path())
        .env("HGL_AI_CONFIG", home.path().join("config.toml"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let profile = hgl_ai_config::install::InstallProfile::load().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        hgl_ai_install::system::lander_unit(&profile.lander_user)
    );
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    for refused in ["--print-root-steps", "--same-user", "--dry-run"] {
        let output = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
            .args(["server", "install", "--print-lander-unit", refused])
            .env_clear()
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{refused}");
    }
}
