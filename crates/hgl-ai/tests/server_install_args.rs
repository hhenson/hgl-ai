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
