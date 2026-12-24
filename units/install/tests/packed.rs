//! The PR gate runs the recipe before cargo integration. Exercise the
//! resulting archive as a tester would, in a separate working directory.
//! This harness isn't a tests.toml step, so unpacking cannot recurse.
#![cfg(feature = "integration")]
use hgl_ai_kit::testing::hub_process::OwnedDir;
use std::{fs, path::PathBuf, process::Command};

#[test]
fn packed_release_tiers_with_parallel_tests() {
    let Some(out) = std::env::var_os("HGL_AI_BUILD_DIR") else {
        return;
    };
    let archive = PathBuf::from(out).join("install-tests.tar");
    if !archive.is_file() {
        return;
    }
    let tmp = OwnedDir::new("packed-install").unwrap();
    let compile = tmp.path().join("artifacts/compile");
    fs::create_dir_all(&compile).unwrap();
    fs::copy(archive, compile.join("install-tests.tar")).unwrap();
    let spec: toml::Table = toml::from_str(include_str!("../tests.toml")).unwrap();
    for step in spec["step"].as_array().unwrap() {
        let env = step.get("env").and_then(toml::Value::as_table);
        let env = env.into_iter().flatten();
        let code = Command::new("/bin/sh")
            .current_dir(tmp.path())
            .env_remove("HGL_AI_BUILD_DIR")
            .env_remove("HGL_INSTALL_TEST_BINARY")
            .env("RUST_TEST_THREADS", "4")
            .envs(env.map(|(name, value)| (name, value.as_str().unwrap())))
            .args(["-ec", step["run"].as_str().unwrap()])
            .status()
            .unwrap();
        assert!(code.success(), "packed step {} failed", step["name"]);
    }
}
