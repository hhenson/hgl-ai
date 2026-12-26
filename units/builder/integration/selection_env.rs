//! hgl-ai#1698 (r23): the changed-path selection reaches a step only from the driver. The
//! builder's own environment holds both keys here, as a builder started inside a narrowed
//! step would; the local executor's direct launch inherits that environment. A gate step,
//! and any step without an offer, still sees them empty and runs its whole suite; an
//! iteration step sees the driver's lists. Integration tier: real `sh` and `git`
//! processes, and the one test in this binary sets its process environment.
#![cfg(all(unix, feature = "integration"))]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use hgl_ai_builder::driver::{self, Meta, Options, Trigger};
use hgl_ai_builder::exec::local::Local;
use hgl_ai_builder::exec::{Cancel, Workspace};
use hgl_ai_builder::git::Git;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn an_inherited_selection_never_narrows_a_gate_step() {
    // The only test in this binary: nothing else reads the environment meanwhile.
    unsafe {
        std::env::set_var(
            "HGL_AI_CAP",
            Path::new("tests/support/cap").canonicalize().unwrap(),
        );
        std::env::set_var("HGL_AI_CHANGED_PATHS", "crates/a/src/lib.rs");
        std::env::set_var("HGL_AI_CHANGED_ALL", "crates/a/src/lib.rs");
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("crates/a/src")).unwrap();
    git(&src, &["init", "-q"]);
    std::fs::write(src.join("README.md"), "base\n").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "-q", "-m", "base"]);
    let base = git(&src, &["rev-parse", "HEAD"]);
    std::fs::write(src.join("crates/a/src/lib.rs"), "// change\n").unwrap();
    std::fs::write(src.join("docs.md"), "change\n").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "-q", "-m", "head"]);

    let recipe = hgl_ai_builder::Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "test"
run = 'echo "[${HGL_AI_CHANGED_PATHS-unset}] [${HGL_AI_CHANGED_ALL-unset}]"'
paths = ["crates/**"]
env = { HGL_AI_TEST_SELECT = "changed-paths" }
memcap_gb = 1
[[step]]
name = "other"
run = 'echo "[${HGL_AI_CHANGED_PATHS-unset}] [${HGL_AI_CHANGED_ALL-unset}]"'
memcap_gb = 1
"#,
    )
    .unwrap();
    let ex = Local::new(tmp.path().join("builder"), BTreeMap::new(), Git::default());
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: Some(base.clone()),
        slot: false,
    };
    let run = |gate: bool| {
        let logs = tmp.path().join(if gate { "gate" } else { "iteration" });
        let opts = Options {
            trigger: Trigger::PullRequest {
                base: Some(base.clone()),
                full: false,
            },
            gate,
            log_dir: logs.clone(),
            ..Options::default()
        };
        let d = driver::drive(
            &ex,
            &ws,
            &recipe,
            &Meta::default(),
            &opts,
            &Cancel::default(),
            &mut |_| {},
        );
        assert_eq!(d.summary.status.as_str(), "pass", "gate {gate}");
        let log = |step: &str| std::fs::read_to_string(logs.join(format!("{step}.log"))).unwrap();
        (d.summary, log("test"), log("other"))
    };

    let (gate, test, other) = run(true);
    assert_eq!(test, "[] []\n");
    assert_eq!(other, "[] []\n");
    assert!(!gate.narrowed());

    let (iteration, test, other) = run(false);
    assert_eq!(
        test,
        "[crates/a/src/lib.rs] [crates/a/src/lib.rs docs.md]\n"
    );
    assert_eq!(other, "[] []\n");
    assert!(iteration.narrowed());
}
