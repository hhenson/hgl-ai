// This target alone includes the cases that need private state.
macro_rules! integration_items {
    ($file:literal) => { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/integration/cases/", $file)); };
    ($($items:item)*) => { $($items)* };
}
pub(crate) use integration_items;
include!("../src/main.rs");

/// Run a case in each scratch directory without changing TMPDIR for sibling tests.
/// Only the child executes the fixture.
fn scratch_child(module: &str, case: &str) -> Result<bool> {
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{env, fs, process::Command};

    const CHILD: &str = "HGL_INSTALL_SCRATCH_CASE";
    let name = format!("{}::{case}", module.split_once("::").unwrap().1);
    if env::var(CHILD).as_deref() == Ok(name.as_str()) {
        return Ok(true);
    }
    let root = OwnedDir::new("install-scratch")?;
    for leaf in ["repo#1-tmp", "ordinary-tmp"] {
        let tmp = root.path().join(leaf);
        fs::create_dir(&tmp)?;
        let out = Command::new(env::current_exe()?)
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, &name)
            .env("TMPDIR", &tmp)
            .output()?;
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && said.contains("1 passed"),
            "{leaf}: {said}"
        );
    }
    Ok(false)
}
