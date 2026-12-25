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
    // Outside of the workspaces, for a script that tells its attempts apart.
    let mark = path("mark");
    let mut launcher = Launcher::recorded(root.join("records"), crate::cap::Method::Rlimit);
    launcher.marks.push(root.join("mark"));
    let exec = Local {
        launcher,
        input_root: root.clone(),
        inputs: Default::default(),
        place: None,
        sdk: Default::default(),
        rustup_home: None,
        states: Default::default(),
    };
    let opts = Options {
        release: true,
        times: 1,
        keep_going: true,
        log_dir: root,
        env: vec![("MARK".into(), mark)],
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
    use StepStatus::{Fail, NotRun, Pass};
    use std::os::unix::fs::MetadataExt;
    let fail = "<testsuite><testcase name=\"x\"><failure/></testcase></testsuite>";
    let pass = "<testsuite><testcase name=\"x\"/></testsuite>";
    // What each step does, the result, and the artifacts of the first attempt.
    let cases: [(&str, &str, StepStatus, &[&str]); 13] = [
        (":", ":", Pass, &["note.txt"]),
        (
            ":",
            "echo \"$fail\" >own.xml",
            Fail,
            &["note.txt", "own.xml"],
        ),
        // The same path, written by the step itself.
        (
            ":",
            "echo \"$fail\" >report.xml",
            Fail,
            &["note.txt", "report.xml"],
        ),
        ("mv report.xml .xml", ":", Pass, &["note.txt"]),
        // Nobody could read it before, so nothing shows who wrote it.
        (
            "chmod 0 report.xml",
            "chmod 600 report.xml",
            NotRun,
            &["note.txt"],
        ),
        (
            "chmod 0 report.xml",
            "rm -f report.xml; echo \"$pass\" >report.xml",
            Pass,
            &["note.txt", "report.xml"],
        ),
        (
            "mkdir sub; mv report.xml sub; chmod 0 sub",
            "chmod 700 sub",
            NotRun,
            &["note.txt"],
        ),
        // What the step writes in the same directory is its own.
        (
            "mkdir sub; mv report.xml sub; chmod 0 sub",
            "chmod 700 sub; rm sub/report.xml; echo \"$fail\" >sub/own.xml",
            Fail,
            &["note.txt", "own.xml"],
        ),
        // One file with two names, of which one is no report.
        ("ln -f report.xml note.txt", ":", Pass, &["note.txt"]),
        ("ln -f report.xml note.txt", "rm note.txt", Pass, &[]),
        (
            "ln -f report.xml note.txt",
            "mv note.txt own.xml",
            NotRun,
            &[],
        ),
        ("ln report.xml same.xml", ":", Pass, &["note.txt"]),
        (
            "ln report.xml same.xml",
            "rm report.xml",
            Pass,
            &["note.txt"],
        ),
    ];
    for parser in ["junit", "catch2"] {
        for (seed, own, status, artifacts) in cases {
            let recipe = format!(
                "repo='fixture'\n[[step]]\nname='seed'\nrun='tests/check seed'\n\
                 [[step]]\nname='judged'\nrun='tests/check judged'\nneeds=['step:seed']\n\
                 parser='{parser}'\nartifacts=['*.txt', '*.xml', 'sub/*.xml']\n"
            );
            let script = format!(
                "#!/bin/sh\nset -eu\nfail='{fail}'\npass='{pass}'\nif test \"$1\" = seed; then\n  \
                 echo \"<!--seed-->$fail\" >report.xml\n  echo note >note.txt\n  {seed}\nelse\n  \
                 test -f note.txt || exit 9\n  {own}\nfi\n"
            );
            let (dir, summary) = drive(&recipe, &script);
            // Nothing is closed to root, so there it is known who wrote the report.
            let root = dir.path().metadata().unwrap().uid() == 0;
            let status = match seed.contains("chmod 0") && status == NotRun && root {
                true => Pass,
                false => status,
            };
            let case = format!("{parser}, {seed}, {own}");
            let [first, judged] = &summary.steps[..] else {
                panic!("{case}: {summary:?}")
            };
            assert_eq!(first.status, Pass, "{case}: {first:?}");
            assert_eq!(judged.exit, Some(0), "{case}: {judged:?}");
            assert_eq!(judged.status, status, "{case}: {judged:?}");
            let retried = judged.first_attempt.as_ref();
            assert_eq!(retried.is_some(), status == Fail, "{case}: {judged:?}");
            // A file that is no report is still handed on, by the first attempt.
            let kept = retried.map_or(&judged.artifacts, |first| &first.artifacts);
            let kept: Vec<_> = kept
                .iter()
                .map(|path| path.rsplit('/').next().unwrap())
                .collect();
            assert_eq!(kept, artifacts, "{case}: {judged:?}");
        }
    }
}

/// The pass is of the prerequisite. Before the retry it could not be read, or not be named.
#[test]
fn a_report_that_could_not_be_listed_clears_no_failure_under_a_new_name() {
    // The artifacts, and what the prerequisite, the first attempt and the retry do.
    let mut cases = vec![
        (
            "'*.xml', 'sub/*.xml'",
            "mkdir sub; mv old.xml sub; chmod 0 sub",
            "chmod 700 sub; rm sub/old.xml",
            "chmod 700 sub; mv sub/old.xml result.xml",
        ),
        (
            "'*.txt', '*.xml'",
            "mv old.xml old.txt; chmod 0 old.txt",
            "rm -f old.txt",
            "chmod 600 old.txt; mv old.txt result.xml",
        ),
    ];
    // Other filesystems can refuse a name that is not UTF-8.
    if cfg!(target_os = "linux") {
        for (artifacts, seed) in [
            ("'*.xml'", "mv old.xml \"$bytes.xml\""),
            ("'*.txt', '*.xml'", "mv old.xml \"$bytes.txt\""),
        ] {
            cases.push((
                artifacts,
                seed,
                "rm -f \"$bytes.xml\" \"$bytes.txt\"",
                "for old in \"$bytes.xml\" \"$bytes.txt\"; do\n    \
                 if test -f \"$old\"; then mv \"$old\" result.xml; fi\n  done",
            ));
        }
    }
    for parser in ["junit", "catch2"] {
        for (artifacts, seed, first, retry) in &cases {
            let recipe = format!(
                "repo='fixture'\n[[step]]\nname='seed'\nrun='tests/check seed'\n\
                 [[step]]\nname='judged'\nrun='tests/check judged'\nneeds=['step:seed']\n\
                 parser='{parser}'\nartifacts=[{artifacts}]\n"
            );
            let script = format!(
                r#"#!/bin/sh
set -eu
bytes=$(printf 'old\377')
if test "$1" = seed; then
  echo '<testsuite><testcase name="x"/></testsuite>' >old.xml
  {seed}
elif mkdir "$MARK/first" 2>/dev/null; then
  {first}
  echo '<testsuite><testcase name="x"><failure/></testcase></testsuite>' >result.xml
else
  {retry}
  test -f result.xml
fi
"#
            );
            let (_dir, summary) = drive(&recipe, &script);
            let judged = &summary.steps[1];
            let case = format!("{parser}, {seed}: {judged:?}");
            assert_eq!(judged.exit, Some(0), "{case}");
            assert!(judged.first_attempt.is_some(), "{case}");
            assert_eq!(judged.status, StepStatus::NotRun, "{case}");
            assert!(!judged.flaky && judged.artifacts.is_empty(), "{case}");
        }
    }
}
