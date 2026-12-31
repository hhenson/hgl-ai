// This target alone includes the cases that need private state.
macro_rules! integration_items {
    ($file:literal) => { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/integration/cases/", $file)); };
    ($($items:item)*) => { $($items)* };
}
pub(crate) use integration_items;
include!("../src/lib.rs");

/// Whether this process is one of its own for the case `name` of `module`. If not, the case
/// has run in such a one, and passed: a limit is the whole process's.
async fn alone(module: &str, name: &str) -> bool {
    const ALONE: &str = "HGL_AI_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let (_, module) = module.split_once("::").unwrap();
    let out = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{name}"), "--nocapture"])
        .env(ALONE, "1")
        .output()
        .await
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{out:?}");
    false
}
