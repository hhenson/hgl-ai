//! What a step finds of its prerequisites, in real workspaces.
use super::*;
use crate::exec::{launch::Launcher, local::Local};
use std::os::unix::fs::PermissionsExt;

/// Run the steps of `recipe`, all of them the program `script`, one after another.
fn drive(recipe: &str, script: &str) -> (tempfile::TempDir, crate::build::Summary) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let path = |name: &str| {
        let p = root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.display().to_string()
    };
    let ws = Workspace {
        src: path("pack"),
        build: path("out"),
        tmp: path("scratch"),
    };
    path("pack/tests");
    let program = root.join("pack/tests/check");
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exec = Local {
        launcher: Launcher::recorded(root.join("records"), crate::cap::Method::Rlimit),
        input_root: root.clone(),
        inputs: Default::default(),
        sdk: Default::default(),
        rustup_home: None,
        states: Default::default(),
    };
    let opts = Options {
        release: true,
        times: 1,
        keep_going: true,
        log_dir: root,
        ..Default::default()
    };
    let done = crate::driver::drive_at_width::<1>(
        &exec,
        &ws,
        &Recipe::parse(recipe).unwrap(),
        &Default::default(),
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    (dir, done.summary)
}

/// hgl-ai#3206: the failure in a prerequisite's report started a retry of the dependent.
#[test]
fn a_report_of_a_prerequisite_does_not_judge_the_first_attempt() {
    let fail = "<testsuite><testcase name=\"x\"><failure/></testcase></testsuite>";
    for parser in ["junit", "catch2"] {
        for (own, status, artifacts) in [
            (":", StepStatus::Pass, 1),
            ("echo \"$fail\" >own.xml", StepStatus::Fail, 2),
            // The same path, written by the step itself.
            ("echo \"$fail\" >report.xml", StepStatus::Fail, 2),
        ] {
            let recipe = format!(
                "repo='fixture'\n[[step]]\nname='seed'\nrun='tests/check seed'\n\
                 [[step]]\nname='judged'\nrun='tests/check judged'\nneeds=['step:seed']\n\
                 parser='{parser}'\nartifacts=['*.xml', '*.txt']\n"
            );
            let script = format!(
                "#!/bin/sh\nset -eu\nfail='{fail}'\nif test \"$1\" = seed; then\n  \
                 echo \"<!--seed-->$fail\" >report.xml\n  echo note >note.txt\nelse\n  \
                 test -f report.xml || exit 9\n  {own}\nfi\n"
            );
            let (_dir, summary) = drive(&recipe, &script);
            let [seed, judged] = &summary.steps[..] else {
                panic!("{summary:?}")
            };
            assert_eq!(seed.status, StepStatus::Pass, "{seed:?}");
            assert_eq!(judged.exit, Some(0), "{judged:?}");
            assert_eq!(judged.status, status, "{parser} {own}: {judged:?}");
            let failed = status == StepStatus::Fail;
            assert_eq!(judged.first_attempt.is_some(), failed, "{judged:?}");
            // A file that is no report is still handed on, by the first attempt.
            let first = judged.first_attempt.as_ref();
            let kept = first.map_or(&judged.artifacts, |first| &first.artifacts);
            assert_eq!(kept.len(), artifacts, "{judged:?}");
            assert!(kept.iter().any(|path| path.ends_with("/note.txt")));
        }
    }
}
