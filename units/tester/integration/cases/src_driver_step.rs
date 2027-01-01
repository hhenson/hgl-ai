#[cfg(all(unix, test, feature = "integration"))]
#[test]
fn named_programs_parse_only_the_final_command_in_the_shared_workspace() {
    use std::os::unix::fs::PermissionsExt;

    for (diagnostic, runner) in [(false, false), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("pack/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let setup = bin.join("prepare");
        std::fs::write(
            &setup,
            r#"#!/bin/sh
set -eu
echo 'setup banner'
echo 'test probe ... FAILED' >&2
echo ready >"$TMPDIR/prepared"
echo ready >"$HOME/config"
"#,
        )
        .unwrap();
        std::fs::set_permissions(setup, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut recipe = Recipe::parse(
            r#"
repo = "fixture"
[[step]]
name = "suite"
run = "bin/prepare && tests/check"
parser = "cargo"
"#,
        )
        .unwrap();
        if runner {
            recipe.steps[0]
                .env
                .insert(test_retry::MODE.into(), "1".into());
        }
        let script = r#"#!/bin/sh
set -eu
test -s "$TMPDIR/prepared" && test -s "$HOME/config" || exit 2
if test -n "${HGL_AI_RETRY_PROGRAM_IDS:-}"; then
  echo 'hgl-test-programs-plan ["check"]'
  echo 'hgl-test-program ["check",true]'
  echo 'hgl-test-programs-complete 1'
else
  echo 'test check ... ok'
fi
"#;
        let opts = Options {
            times: 1,
            only: Some(vec!["suite".into()]),
            program_ids: diagnostic.then(|| [("suite".into(), vec!["check".into()])].into()),
            ..Default::default()
        };
        let done = packed_with_options(root.clone(), &recipe, script, 1 << 20, opts);
        assert_eq!(done.summary.exit, Some(0), "{:?}", done.summary);
        let log = std::fs::read_to_string(root.join("suite.log")).unwrap();
        assert_eq!(log.contains("setup banner"), !diagnostic);
        assert_eq!(log.contains("test probe ... FAILED"), !diagnostic);
        let expected = if diagnostic {
            StepStatus::Pass
        } else {
            StepStatus::Fail
        };
        assert_eq!(done.summary.status, expected, "{log}");
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn quoted_comment_opener_cannot_hide_a_packed_failure() {
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (prefix, tail) in [
            (
                r#"diagnostic: expected "<!--""#,
                "<!-- actual XML trailer -->",
            ),
            (
                r#"diagnostic: expected "<!-- comment""#,
                r#"diagnostic: expected "-->""#,
            ),
            (
                r#"diagnostic: expected "<!-- <!-- comment""#,
                r#"diagnostic: expected "-->""#,
            ),
            (
                "diagnostic: expected <?example",
                r#"diagnostic: expected "?>""#,
            ),
        ] {
            let script = format!(
                r#"#!/bin/sh
echo '{prefix}'
echo '<testsuite><testcase name="broken"><failure/></testcase></testsuite>'
echo '{tail}'
echo '<testsuite><testcase name="saved"/></testsuite>' >report.xml
"#
            );
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let done = packed_completion(
                root,
                &recipe,
                &script,
                1,
                crate::exec::launch::PIPED_LOG_BYTES,
            );
            assert_eq!(done.summary.status, StepStatus::Fail, "{parser} {script}");
            assert!(!done.summary.flaky);
            assert_eq!(done.parsed.tests[0].name, "broken");
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn completed_failures_after_unterminated_diagnostic_attributes_keep_their_ranges() {
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (prefix, case) in [
            (
                r#"<detail><detail attr="unterminated</detail><testcase name="> example"/></detail>"#,
                r#"<testcase name="real"><failure/></testcase>"#,
            ),
            (
                r#"<detail><detail attr="unterminated</detail></other></detail>"#,
                r#"<testcase name="> threshold"><failure/></testcase>"#,
            ),
            (
                r#"<detail><detail attr="unterminated</detail><other></detail>"#,
                r#"<testcase name="> threshold"><failure/></testcase>"#,
            ),
            (
                r#"<detail attr="unterminated</detail>"#,
                r#"<testcase classname='x > y' name="> threshold"><failure/></testcase>"#,
            ),
            (
                r#"<detail><part attr="unterminated</part></detail>"#,
                r#"<testcase name="> threshold"><failure/></testcase>"#,
            ),
        ] {
            let report = format!("<testsuite>{prefix}{case}</testsuite>");
            for redirect in ["", ">saved.xml"] {
                let script = format!("#!/bin/sh\ncat {redirect} <<'END'\n{report}\nEND\n");
                let dir = tempfile::tempdir().unwrap();
                let done = packed_completion(
                    dir.path().canonicalize().unwrap(),
                    &recipe,
                    &script,
                    1,
                    crate::exec::launch::PIPED_LOG_BYTES,
                );
                assert_eq!(done.summary.exit, Some(0));
                assert_eq!(
                    done.summary.status,
                    StepStatus::Fail,
                    "{parser} {redirect} {report}"
                );
                assert!(!done.summary.flaky);
                assert_eq!(done.parsed.tests.len(), 1);
                let test = &done.parsed.tests[0];
                assert_eq!(&report[test.start as usize..test.end as usize], case);
            }
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn packed_xml_recovers_only_independent_failures_after_a_framing_error() {
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'"
        ))
        .unwrap();
        for (output, expected) in [
            (
                r#"<testsuite><detail example="</sample><sample attr="/><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"<testsuite><detail example="<sample>\"/><testcase name='example'><failure/></testcase>">"quoted body"</detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="x < y <sample>\"/><testcase name='example'><failure/></testcase>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="<sample>\"/><testcase name='example'><failure/></testcase></sample>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="<sample></sample> code="/>expected ">"<testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"<testsuite><detail example="<sample attr="/><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"<testsuite><detail example="<sample>\"/><testcase name='broken'><failure/></testcase><![CDATA[">]]></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"diagnostic: <detail example="<sample>\"/><testsuite><testcase name='example'><failure/></testcase></testsuite>"></detail>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="prefix
<sample>\"/><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<testsuite><testcase name='broken'><failure><detail><failure </detail></failure></testcase><testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                r#"<detail example="<sample>\"/>
<testsuite><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<testsuite><testcase name='broken'><failure><detail><part </detail></failure></testcase><testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                r#"diagnostic: expected "
<!--
<testsuite><testcase name='example'><failure/></testcase></testsuite>
-->
<testsuite><testcase name='ok'/></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "diagnostic: <?example <literal>?> <testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "diagnostic: </detail\n<testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "</detail\"><testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "<testsuite><system-out <testcase name='example'><failure/></testcase></system-out></testsuite>",
                StepStatus::NotRun,
            ),
            (
                "<testsuite><system-out><detail </system-out><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "<diagnostic <testsuite><testcase name='example'><failure/></testcase></testsuite></diagnostic>",
                StepStatus::NotRun,
            ),
            (
                "<diagnostic><detail></diagnostic><testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
        ] {
            let script = format!("#!/bin/sh\ncat <<'END'\n{output}\nEND\n");
            let dir = tempfile::tempdir().unwrap();
            let done = packed_completion(
                dir.path().canonicalize().unwrap(),
                &recipe,
                &script,
                1,
                crate::exec::launch::PIPED_LOG_BYTES,
            );
            assert_eq!(done.summary.status, expected, "{parser} {output}");
            assert!(!done.summary.flaky);
            if expected == StepStatus::Fail {
                assert_eq!(done.parsed.tests[0].name, "broken");
            } else {
                assert!(done.parsed.tests.is_empty());
            }
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn leading_xml_example_does_not_invalidate_a_packed_pass() {
    let script = r#"#!/bin/sh
echo '<!-- Example: <testsuite> -->'
echo '<testsuite><testcase name="inline"/></testsuite>'
echo '<testsuite><testcase name="saved"/></testsuite>' >report.xml
"#;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let done = packed_completion(
            root,
            &recipe,
            script,
            1,
            crate::exec::launch::PIPED_LOG_BYTES,
        );
        assert_eq!(done.summary.status, StepStatus::Pass);
        assert_eq!(done.parsed.tests.len(), 2);
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn failed_rotation_keeps_original_inline_and_artifact_ranges_readable() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    let inline = r#"<testcase name="inline"><failure message="inline"/></testcase>"#;
    let saved = r#"<testcase name="saved"><failure message="saved"/></testcase>"#;
    let script = format!(
        r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
    echo 'retry log'
else
    echo '<testsuite>{inline}</testsuite>'
    echo '<testsuite>{saved}</testsuite>' >report.xml
fi
"#
    );
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for blocked in ["artifacts/suite@first", "suite@first.log"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            std::fs::create_dir_all(root.join(blocked)).unwrap();
            std::fs::write(root.join(blocked).join("block"), b"occupied").unwrap();
            let done = packed_completion(root.clone(), &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(
                done.summary.status,
                if blocked.starts_with("artifacts/") {
                    StepStatus::NotRun
                } else {
                    StepStatus::Fail
                }
            );
            let summary = serde_json::from_value(serde_json::json!({
                "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
                "executor": "local", "status": "fail", "started_at": "now", "log_dir": "",
                "steps": [done.summary]
            }))
            .unwrap();
            assert_eq!(done.parsed.tests.len(), 2);
            for (test, expected) in done.parsed.tests.iter().zip([inline, saved]) {
                let selector = test.source.as_deref().unwrap_or("suite");
                let range = format!("{}-{}", test.start, test.end);
                let bytes =
                    crate::log::read(&root, &summary, Some(selector), Some(&range)).unwrap();
                assert_eq!(bytes, expected.as_bytes(), "{parser} {blocked} {selector}");
            }
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn retry_needs_a_unique_named_case_across_inline_and_saved_xml() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    let fail = r#"<testcase classname="c" name="x"><failure message="bad"/></testcase>"#;
    let pass = r#"<testcase classname="c" name="x"/>"#;
    let unnamed = r#"<testcase classname="c"><failure message="bad"/></testcase>"#;
    let empty = r#"<testcase classname="c" name=""/>"#;
    let spaces = fail.replace('x', "a b") + &pass.replace('x', "a\tb");
    let fresh = pass.replace('x', "a b");
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (first, stdout, retry, retry_stdout, wrap) in [
            (fail, pass, pass, "", false),
            (pass, fail, pass, "", false),
            (fail, "", pass, pass, false),
            (unnamed, "", empty, "", false),
            (&spaces, "", &fresh, "", false),
            (fail, pass, pass, "", true),
            (fail, "", pass, pass, true),
        ] {
            let (open, close) = if wrap {
                ("<testsuites>", "</testsuites>")
            } else {
                ("", "")
            };
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
  printf '%s\n' '<testsuite name="s">{retry}</testsuite>' >fresh.xml
  printf '%s\n' '{open}<testsuite name="s">{retry_stdout}</testsuite>{close}'
else
  printf '%s\n' '<testsuite name="s">{first}</testsuite>' >failed.xml
  printf '%s\n' '{open}<testsuite name="s">{stdout}</testsuite>{close}'
fi
"#
            );
            let done = packed_completion(root.clone(), &recipe, &script, 1, PIPED_LOG_BYTES);
            let got = done.summary;
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, StepStatus::NotRun, "{parser} {script} {got:?}");
            assert!(!got.flaky);
            let first = got.first_attempt.unwrap();
            let bad = done
                .parsed
                .tests
                .iter()
                .find(|t| t.outcome == parse::Outcome::Fail)
                .unwrap();
            assert_eq!(bad.message, "bad");
            let source = bad.source.as_deref().unwrap();
            let file = if stdout == fail {
                assert_eq!(source, "suite@first");
                root.join("suite@first.log")
            } else {
                assert_eq!(source, first.artifacts[0]);
                root.join(source)
            };
            let evidence = std::fs::read_to_string(file).unwrap();
            assert!(evidence[bad.start as usize..bad.end as usize].contains("<failure"));
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn retry_needs_fresh_xml_after_a_reported_failure() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (retry, expected) in [
            (":", StepStatus::NotRun),
            (
                "echo '<testsuite><testcase name=\"y\"/></testsuite>' >fresh.xml",
                StepStatus::NotRun,
            ),
            (
                "echo '<testsuite name=\"other\"><testcase name=\"x\"/></testsuite>'",
                StepStatus::NotRun,
            ),
            (
                "echo '<testsuite><testcase classname=\"other.global\" name=\"x\"/></testsuite>'",
                StepStatus::NotRun,
            ),
            ("echo '<testsuite/>' >fresh.xml", StepStatus::NotRun),
            (
                r#"echo "<diagnostic>$pass</diagnostic>""#,
                StepStatus::NotRun,
            ),
            (r#"echo "<diagnostic/>$pass""#, StepStatus::Pass),
            (
                r#"echo 'diagnostic: <detail/> <?hint'
                   echo '<testsuite><testcase name="real"><failure/></testcase></testsuite>'
                   echo '?>'
                   echo "$pass""#,
                StepStatus::Fail,
            ),
            (
                r#"echo 'diagnostic: expected "'
                   echo "$pass"
                   echo '"'
                   echo '<testsuite/>'"#,
                StepStatus::NotRun,
            ),
            (
                r#"cat >fresh.xml <<'REPORT'
<!DOCTYPE testsuite [
  <!ENTITY sample "><testsuite><testcase name='x'/></testsuite>">
]>
<testsuite/>
REPORT"#,
                StepStatus::NotRun,
            ),
            (
                r#"echo 'diagnostic: expected "<!-- <testsuite><testcase name="x"/></testsuite> -->"'"#,
                StepStatus::NotRun,
            ),
            (
                r#"echo '<?xml version="1.0"?>'
                   echo "<?example $pass ?>"
                   echo '<testsuite/>'"#,
                StepStatus::NotRun,
            ),
            (
                r#"echo '<?xml version="1.0"?>'
                   echo "<?example $pass ?>"
                   echo "$pass""#,
                StepStatus::Pass,
            ),
            (
                "echo '<testsuite><testcase name=\"x\"><skipped/></testcase></testsuite>'",
                StepStatus::NotRun,
            ),
            ("echo \"$pass\" >fresh.xml", StepStatus::Pass),
            (
                r#"echo "$pass" >report.xml; echo "$pass" >fresh.xml"#,
                StepStatus::NotRun,
            ),
            ("echo \"$pass\"; echo 'elapsed < 1s' >&2", StepStatus::Pass),
            (
                "echo \"$pass\"; echo 'elapsed < 1s' >&2; echo '<testsuite><testcase'",
                StepStatus::NotRun,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
  pass='<testsuite><testcase name="x"/></testsuite>'
  {retry}
else
  echo '<testsuite><testcase name="x"><failure/></testcase></testsuite>' >report.xml
fi
"#
            );
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, expected, "{parser} {retry} {got:?}");
            assert_eq!(got.flaky, expected == StepStatus::Pass);
            let first = got.first_attempt.unwrap();
            assert_eq!(first.exit, Some(0));
            assert_eq!(first.artifacts.len(), 1);
            assert!(first.artifacts[0].ends_with("/report.xml"));
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn inline_suites_keep_separate_results_and_require_all_failures_to_pass() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'"
        ))
        .unwrap();
        let fail = "<testsuite><testcase name=\"x\"><failure/></testcase></testsuite>";
        let pass = "<testsuite><testcase name=\"x\"/></testsuite>";
        let other = "<testsuite><testcase name=\"y\"><failure/></testcase></testsuite>";
        let both = "<testsuite><testcase name=\"y\"/><testcase name=\"x\"/></testsuite>";
        for (second, retry, expected) in [
            (pass, "", StepStatus::Fail),
            (fail, pass, StepStatus::NotRun),
            (
                fail,
                "<testsuite><testcase name=\"x\"/><testcase name=\"x\"/></testsuite>",
                StepStatus::NotRun,
            ),
            (other, pass, StepStatus::NotRun),
            (other, both, StepStatus::Pass),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null && test -n '{retry}'; then
  echo '{retry}'
else
  echo '{fail}'
  echo 'elapsed < 1s' >&2
  echo '{second}'
fi
"#
            );
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert!(got.first_attempt.is_some(), "{got:?}");
            assert_eq!(got.status, expected, "{parser} {second} {retry} {got:?}");
            assert_eq!(got.flaky, expected == StepStatus::Pass);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn incomplete_first_xml_cannot_be_cleared_by_passing_the_visible_case() {
    use crate::exec::{ARTIFACT_FILES, launch::PIPED_LOG_BYTES};
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        let overflow = format!(
            r#"
echo "$bad</testsuite>" >a.xml
i=1
while test "$i" -lt {ARTIFACT_FILES}; do
  echo '<testsuite/>' >"b$i.xml"
  i=$((i+1))
done
echo '<testsuite><testcase name="y"><failure/></testcase></testsuite>' >z.xml"#
        );
        for first in [
            overflow.as_str(),
            r#"echo "$bad<testcase name='y'><failure>""#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
  echo '<testsuite><testcase name="x"/></testsuite>' >fresh.xml
else
  bad='<testsuite><testcase name="x"><failure/></testcase>'
  {first}
fi
"#
            );
            let got = packed_suite(
                dir.path().canonicalize().unwrap(),
                &recipe,
                &script,
                1,
                PIPED_LOG_BYTES,
            );
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert!(got.first_attempt.is_some(), "{got:?}");
            assert_eq!(got.artifacts.len(), 1);
            assert_eq!(got.status, StepStatus::NotRun, "{got:?}");
            assert!(!got.flaky);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn colliding_xml_failures_cannot_be_cleared_by_report_paths() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (retry, fresh) in [
            ("cp a.xml copied.tmp; mv -f copied.tmp b.xml", 1),
            (r#"echo "$pass" >b.xml"#, 1),
            (r#"echo "$pass" >a.xml; echo "$pass" >copy.xml"#, 2),
            (r#"echo "$pass" >a.xml; echo "$pass" >b.xml"#, 2),
            ("mv -f a.xml b.xml", 0),
            ("ln -f a.xml b.xml", 0),
            (r#"mv -f a.xml b.xml; echo "$pass" >a.xml"#, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
pass='<testsuite name="s"><testcase classname="c" name="x"/></testsuite>'
if ! mkdir "$MARK" 2>/dev/null; then
  {retry}
else
  echo "<!--first-->$pass" >a.xml
  echo '<!--first--><testsuite name="s"><testcase classname="c" name="x"><failure/></testcase></testsuite>' >b.xml
fi
"#
            );
            // Both attempts find these reports in their workspace. The first writes its own.
            let root = dir.path().canonicalize().unwrap();
            std::fs::create_dir(root.join("pack")).unwrap();
            for (name, body) in [
                (
                    "a.xml",
                    r#"<!--initial--><testsuite name="s"><testcase classname="c" name="x"/></testsuite>"#,
                ),
                (
                    "b.xml",
                    r#"<testsuite name="s"><testcase classname="c" name="x"><failure/></testcase></testsuite>"#,
                ),
            ] {
                std::fs::write(root.join("pack").join(name), body).unwrap();
            }
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.first_attempt.as_ref().unwrap().artifacts.len(), 2);
            assert_eq!(got.artifacts.len(), fresh, "{retry}: {got:?}");
            assert_eq!(got.status, StepStatus::NotRun, "{retry}: {got:?}");
            assert!(!got.flaky);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn incomplete_xml_cannot_clear_a_failure_or_produce_a_pass() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']")).unwrap();
        for (result, tail, expected) in [
            (
                "",
                r#"<detail example="</sample><sample attr="/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='example'><failure/></testcase>">"quoted body"</detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="x < y <sample>\"/><testcase name='example'><failure/></testcase>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='example'><failure/></testcase></sample>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="<sample></sample> code="/>expected ">"<testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample attr="/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='real'><failure/></testcase><![CDATA[">]]></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='example'><failure/></testcase>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="prefix
<sample>\"/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<failure><detail><failure </detail></failure>",
                "<testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<failure><detail><part </detail></failure>",
                "<testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            ("", "<testcase name='cut'><failure>", StepStatus::NotRun),
            (
                "<failure/>",
                "<testcase name='cut'><failure>",
                StepStatus::Fail,
            ),
            (
                "",
                "<system-out <testcase name='example'><failure/></testcase></system-out></testsuite>",
                StepStatus::NotRun,
            ),
            (
                "",
                "<system-out><detail </system-out><testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
out=first.xml
if ! mkdir "$MARK" 2>/dev/null; then out=second.xml; fi
cat >"$out" <<'REPORT'
<testsuite><testcase name="done">{result}</testcase>{tail}
REPORT
"#
            );
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, expected, "{got:?}");
            assert!(!got.flaky);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn rejected_artifact_directory_only_affects_possible_xml_globs() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        for (glob, expected) in [("*.txt", StepStatus::Pass), ("*.x?l", StepStatus::NotRun)] {
            let recipe = Recipe::parse(&format!("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['report.xml','notes/{glob}']")).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            std::fs::create_dir(root.join("pack")).unwrap();
            std::fs::create_dir(root.join("outside")).unwrap();
            std::fs::write(root.join("outside/note.txt"), "private").unwrap();
            std::os::unix::fs::symlink("../outside", root.join("pack/notes")).unwrap();
            let script =
                "#!/bin/sh\necho '<testsuite><testcase name=\"ok\"/></testsuite>' >report.xml\n";
            let got = packed_suite(root, &recipe, script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, expected, "{got:?}");
            assert_eq!(got.artifacts.len(), 1);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn lost_xml_report_prevents_a_zero_exit_pass() {
    use crate::exec::{ARTIFACT_FILES, ArtifactLimit, launch::PIPED_LOG_BYTES};
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let script = format!(
            r#"#!/bin/sh
set -eu
i=0
while test "$i" -lt {ARTIFACT_FILES}; do
  echo '<testsuite><testcase name="passed"/></testsuite>' >"a$i.xml"
  i=$((i+1))
done
echo '<testsuite><testcase name="lost"><failure/></testcase></testsuite>' >z.xml
"#
        );
        let result = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
        assert_eq!(result.exit, Some(0), "{result:?}");
        assert_eq!(result.artifacts.len(), ARTIFACT_FILES);
        assert_eq!(result.status, StepStatus::NotRun);
        let why = result.reason.unwrap();
        assert!(why.contains("XML reports for verdict: z.xml ("), "{why}");
        assert!(why.ends_with("): a step keeps at most 100 files"), "{why}");

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("pack")).unwrap();
        std::fs::File::create(root.join("pack/large.xml"))
            .unwrap()
            .set_len(ArtifactLimit::default().0 + 1)
            .unwrap();
        let result = packed_suite(root, &recipe, "#!/bin/sh\nexit 0\n", 1, PIPED_LOG_BYTES);
        assert_eq!(result.exit, Some(0), "{result:?}");
        assert_eq!(result.status, StepStatus::NotRun);
        assert_eq!(
            result.reason.unwrap(),
            "incomplete XML reports for verdict: large.xml (257M): \
             a step keeps 256M of artifacts (tester.step_artifacts_mib)"
        );
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn zero_exit_packed_failure_after_the_last_retained_byte_cannot_pass() {
    let recipe =
        Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='cargo'")
            .unwrap();
    for (times, first) in [(1, "FAILED"), (2, "ok")] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let script = format!(
            r#"#!/bin/sh
if ! mkdir "$MARK" 2>/dev/null; then
  echo 'test x ... FAILED'
  touch "$MARK/twice"
else
  echo 'test x ... {first}'
fi
"#
        );
        // Spend the entire budget on the first complete line.
        let budget = format!("test x ... {first}\n").len() as u64;
        let result = packed_suite(root.clone(), &recipe, &script, times, budget);
        assert!(root.join("marks/mark/twice").exists(), "{result:?}");
        assert_eq!(result.exit, Some(0));
        assert_eq!(result.status, StepStatus::NotRun);
        assert!(!result.flaky);
        assert_eq!(result.first_attempt.is_some(), times == 1);
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn truncated_first_cargo_log_survives_a_silent_retry_as_incomplete() {
    let recipe =
        Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='cargo'")
            .unwrap();
    let prefix = "ordinary output\n";
    for (tail, expected, reason) in [
        ("", StepStatus::Pass, None),
        (
            "echo 'test x ... FAILED'",
            StepStatus::NotRun,
            Some(INCOMPLETE_OUTPUT),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let script = format!(
            r#"#!/bin/sh
if mkdir "$MARK" 2>/dev/null; then
  printf '%s' '{prefix}'
  {tail}
  exit 1
fi
exit 0
"#
        );
        let result = packed_suite(root.clone(), &recipe, &script, 1, prefix.len() as u64);
        assert_eq!(result.status, expected, "{result:?}");
        assert_eq!(result.exit, Some(0));
        assert_eq!(result.flaky, expected == StepStatus::Pass);
        assert_eq!(result.reason.as_deref(), reason);
        let first = result.first_attempt.unwrap();
        assert_eq!(first.exit, Some(1));
        assert_eq!(first.reason.as_deref(), reason);
        assert_eq!(first.log_bytes, prefix.len() as u64);
        assert_eq!(
            std::fs::read_to_string(root.join("suite@first.log")).unwrap(),
            prefix
        );
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn a_failed_setup_reports_nothing_from_the_shared_pack() {
    let recipe = Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='junit'\nartifacts=['report.xml']").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("pack")).unwrap();
    let report = "<testsuite><testcase name='packed'><failure/></testcase></testsuite>";
    std::fs::write(root.join("pack/report.xml"), report).unwrap();
    // A path this long has no copy: the workspace is a few names deeper.
    let mut deep = root.join("pack");
    let longest = libc::PATH_MAX as usize - 2;
    while longest - deep.as_os_str().len() > 1 {
        let left = longest - deep.as_os_str().len() - 1;
        deep.push("d".repeat(left.min(200)));
        std::fs::create_dir(&deep).unwrap();
    }
    let done = packed_completion(root.clone(), &recipe, "#!/bin/sh\n", 1, 1 << 20);
    assert_eq!(done.summary.status, StepStatus::NotRun);
    let reason = done.summary.reason.unwrap();
    assert!(reason.contains("workspace"), "{reason}");
    assert!(done.summary.artifacts.is_empty() && done.parsed.tests.is_empty());
    assert!(!root.join("scratch/s0.run").exists());
}

/// Two steps that run at the same time, one that builds on the first, and one
/// whose first attempt leaves a file that would fail its retry.
#[cfg(all(test, feature = "integration"))]
#[test]
fn packed_steps_and_retries_share_only_declared_state() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let script = r#"#!/bin/sh
set -eu
meet() { # Both sides pass only once both have written.
  if test "$1" = left; then echo >"$MARK/one"; read -r _ <"$MARK/two"
  else read -r _ <"$MARK/one"; echo >"$MARK/two"; fi
}
# A side that fails must not leave the other waiting.
trap 'code=$?; test $code = 0 || { echo >"$MARK/one"; echo >"$MARK/two"; }; exit $code' EXIT
test "$(cat input)" = packed
case "$1" in
left | right)
  test ! -e state
  test ! -e "$HGL_AI_BUILD_DIR/state"
  echo "$1" >state
  echo "$1" >"$HGL_AI_BUILD_DIR/state"
  echo "$1" >input
  meet "$1"
  test "$(cat state "$HGL_AI_BUILD_DIR/state" input)" = "$(printf '%s\n' "$1" "$1" "$1")"
  echo packed >input ;;
after)
  test "$(cat state)" = left
  test "$(cat "$HGL_AI_BUILD_DIR/state")" = left ;;
flaky)
  test ! -e state
  test ! -e stale
  test ! -e "$TMPDIR/stale"
  touch stale "$TMPDIR/stale"
  echo changed >input
  ! mkdir "$MARK/flaky" 2>/dev/null ;;
esac
"#;
    let mark = root.join("mark");
    std::fs::create_dir(&mark).unwrap();
    let (ws, exec) = packed_fixture(&root, script, &mark);
    std::fs::write(root.join("pack/input"), "packed\n").unwrap();
    // Held open here, so that neither side waits for the other to open it.
    let mut pipes = ["one", "two"].map(|name| {
        let pipe = root.join("mark").join(name);
        let mut mkfifo = std::process::Command::new("mkfifo");
        let made =
            crate::exec::launch::start_child(mkfifo.arg(&pipe)).and_then(|mut child| child.wait());
        assert!(made.unwrap().success());
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(pipe)
            .unwrap()
    });
    let mut text = "repo='fixture'\n".to_owned();
    for (name, needs) in [
        ("left", ""),
        ("right", ""),
        ("after", "'step:left'"),
        ("flaky", ""),
    ] {
        text.push_str(&format!(
            "[[step]]\nname='{name}'\nrun='tests/check {name}'\nneeds=[{needs}]\n"
        ));
    }
    let opts = Options {
        release: true,
        times: 1,
        keep_going: true,
        log_dir: root.clone(),
        env: vec![
            ("MARK".into(), mark.display().to_string()),
            ("HGL_AI_BUILD_DIR".into(), ws.build.clone()),
        ],
        ..Default::default()
    };
    let done = super::drive_at_width::<2>(
        &exec,
        &ws,
        &Recipe::parse(&text).unwrap(),
        &Default::default(),
        &opts,
        &Cancel::default(),
        // A side that never reached its script must not leave the other waiting.
        &mut |summary| {
            let ended = |s: &StepSummary| {
                use StepStatus::{Fail, NotRun, Stopped};
                matches!(s.status, Fail | NotRun | Stopped)
            };
            if summary.steps.iter().any(ended) {
                for pipe in &mut pipes {
                    std::io::Write::write_all(pipe, b"\n").unwrap();
                }
            }
        },
    );
    let rows: Vec<_> = done
        .summary
        .steps
        .iter()
        .map(|s| (s.name.as_str(), s.status, s.flaky))
        .collect();
    assert_eq!(
        rows,
        [
            ("left", StepStatus::Pass, false),
            ("right", StepStatus::Pass, false),
            ("after", StepStatus::Pass, false),
            ("flaky", StepStatus::Pass, true),
        ],
        "{:?}",
        done.summary
    );
    // The unpacked files were read only, and no copy outlives the run.
    assert_eq!(
        std::fs::read_to_string(root.join("pack/input")).unwrap(),
        "packed\n"
    );
    assert!(!root.join("pack/state").exists());
    drop(exec);
    let left = std::fs::read_dir(root.join("scratch")).unwrap();
    assert!(
        left.map(|e| e.unwrap().file_name().into_string().unwrap())
            .all(|name| !name.ends_with(".run"))
    );
}

/// hgl-ai#7509: a link that a test had left kept the next step from starting.
#[cfg(all(test, feature = "integration"))]
#[test]
fn a_link_that_a_step_leaves_stops_the_next_one_only_if_it_leads_out() {
    let script = r#"#!/bin/sh
set -eu
test "$1" = leave || exit 0
echo >file
ln -s none nothing
ln -s file/none through
ln -s loop loop
test "$2" = in || ln -s ../../.. away
"#;
    for (way, refused) in [("in", false), ("out", true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mark = root.join("mark");
        std::fs::create_dir(&mark).unwrap();
        let (ws, exec) = packed_fixture(&root, script, &mark);
        std::fs::create_dir(root.join("pack/artifacts")).unwrap();
        let mut tar = std::process::Command::new("/usr/bin/tar");
        tar.current_dir(root.join("pack"))
            .args(["-cf", "artifacts/tests.tar", "tests"]);
        let made = crate::exec::launch::start_child(&mut tar).and_then(|mut child| child.wait());
        assert!(made.unwrap().success());
        let text = format!(
            "repo='fixture'\n[[step]]\nname='first'\nrun='tests/check leave {way}'\n\
             [[step]]\nname='next'\nneeds=['step:first']\n\
             run='tar -xf artifacts/tests.tar && tests/check next'\n"
        );
        let opts = Options {
            release: true,
            times: 1,
            log_dir: root.clone(),
            ..Default::default()
        };
        let done = super::drive_at_width::<2>(
            &exec,
            &ws,
            &Recipe::parse(&text).unwrap(),
            &Default::default(),
            &opts,
            &Cancel::default(),
            &mut |_| {},
        );
        let [first, next] = &done.summary.steps[..] else {
            panic!("{:?}", done.summary)
        };
        assert_eq!(first.status, StepStatus::Pass, "{first:?}");
        if refused {
            assert_eq!(next.status, StepStatus::NotRun, "{next:?}");
            let why = "test command could not start: link leaves the test workspace, \
                       left by the step first: away";
            assert!(next.reason.as_ref().unwrap().contains(why), "{next:?}");
        } else {
            assert_eq!(next.status, StepStatus::Pass, "{next:?}");
        }
    }
}

/// hgl-ai#6124: a step reads Apple's compiler and SDK, wherever the host has them, and its
/// recipe can name another SDK.
#[cfg(all(test, feature = "integration"))]
#[test]
fn a_step_runs_the_compiler_of_the_developer_directory() {
    use std::os::unix::fs::PermissionsExt;
    // Beside the tester's root, which a step may not read.
    let tools = tempfile::tempdir().unwrap();
    let tools = tools.path().canonicalize().unwrap();
    let (bin, sdk) = (tools.join("usr/bin"), tools.join("SDKs/MacOSX.sdk"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&sdk).unwrap();
    std::fs::write(sdk.join("version"), "27\n").unwrap();
    // Nothing but the shell: no other program has to be on the host's PATH.
    let compiler = "#!/bin/sh\nread -r version <\"$SDKROOT/version\"\necho \"$version\"\n";
    for name in ["cc", "clang"] {
        std::fs::write(bin.join(name), compiler).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join(name), mode).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mark = root.join("mark");
    std::fs::create_dir(&mark).unwrap();
    let script = r#"#!/bin/sh
set -eu
case "$1" in
host)
  # Right before /usr/bin, or last where the host's PATH has none.
  case ":$PATH:" in
  *":$BIN:/usr/bin:"*) ;;
  *:/usr/bin:*) exit 3 ;;
  *":$BIN:") ;;
  *) exit 3 ;;
  esac
  # Without what the operator of this host has before it.
  PATH="$BIN:${PATH#*"$BIN:"}"
  test "$(cc)" = 27 ;;
own) test "$SDKROOT" = recipe ;;
esac
"#;
    let (ws, mut exec) = packed_fixture(&root, script, &mark);
    let found = crate::exec::apple::at(&tools).unwrap();
    exec.apple = std::sync::Arc::new(crate::exec::apple::Host::with(Ok(found)));
    let recipe = "repo='fixture'\n[[step]]\nname='host'\nrun='tests/check host'\n\
                  [[step]]\nname='own'\nrun='tests/check own'\nenv={SDKROOT='recipe'}\n";
    let opts = Options {
        release: true,
        times: 1,
        keep_going: true,
        log_dir: root,
        env: vec![("BIN".into(), bin.display().to_string())],
        ..Default::default()
    };
    let done = super::drive_at_width::<1>(
        &exec,
        &ws,
        &Recipe::parse(recipe).unwrap(),
        &Default::default(),
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    let steps = done.summary.steps.iter();
    let ended: Vec<_> = steps.map(|s| (s.name.as_str(), s.status)).collect();
    let want = [("host", StepStatus::Pass), ("own", StepStatus::Pass)];
    assert_eq!(ended, want, "{:?}", done.summary);
    // The real cap marks nothing: there the read itself is the proof.
    let double = std::env::var_os("HGL_AI_TEST_CAP").is_none();
    assert_eq!(tools.join("granted").exists(), double);
}

/// hgl-ai#6124: on a Mac without a compiler, whether the pack brings one is known when it is
/// there. A step that has none does not run, and stops no other.
#[cfg(all(test, feature = "integration"))]
#[test]
fn a_relative_compiler_is_looked_for_in_the_steps_own_workspace() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mark = root.join("mark");
    std::fs::create_dir(&mark).unwrap();
    let script = "#!/bin/sh\necho >\"$MARK/$1\"\n";
    let (ws, mut exec) = packed_fixture(&root, script, &mark);
    let none = Err("no C compiler".to_owned());
    exec.apple = std::sync::Arc::new(crate::exec::apple::Host::with(none));
    let bin = root.join("pack/bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("cc"), "#!/bin/sh\n").unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(bin.join("cc"), mode).unwrap();
    // A second suite, which has a compiler where the first has none.
    let sub = root.join("pack/sub");
    for dir in ["tests", "late"] {
        std::fs::create_dir_all(sub.join(dir)).unwrap();
    }
    std::fs::copy(root.join("pack/tests/check"), sub.join("tests/check")).unwrap();
    std::fs::copy(bin.join("cc"), sub.join("late/cc")).unwrap();
    let mut recipe = "repo='fixture'\n".to_owned();
    for (name, path) in [
        ("never", "./empty"),
        ("later", "./late"),
        ("first", "./bin"),
    ] {
        recipe.push_str(&format!(
            "[[step]]\nname='{name}'\nneeds=['tool:cc']\nenv={{PATH='{path}:/usr/bin'}}\n\
             run='tests/check {name} && cd sub && tests/check {name}-sub'\n"
        ));
    }
    for (name, more) in [
        ("empty", "needs=['tool:cc']\nenv={PATH='./empty:/usr/bin'}"),
        ("named", "env={CC='./empty/cc'}"),
        (
            "own",
            "needs=['tool:cc']\nenv={PATH='./bin:/usr/bin', CC='./bin/cc'}",
        ),
        ("other", ""),
    ] {
        recipe.push_str(&format!(
            "[[step]]\nname='{name}'\nrun='tests/check {name}'\n{more}\n"
        ));
    }
    let opts = Options {
        release: true,
        times: 1,
        log_dir: root,
        env: vec![("MARK".into(), mark.display().to_string())],
        ..Default::default()
    };
    assert!(!opts.keep_going);
    let done = super::drive_at_width::<1>(
        &exec,
        &ws,
        &Recipe::parse(&recipe).unwrap(),
        &Default::default(),
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    use StepStatus::{NotRun, Pass};
    let steps = &done.summary.steps;
    let ended: Vec<_> = steps.iter().map(|s| s.status).collect();
    let want = [NotRun, Pass, Pass, NotRun, NotRun, Pass, Pass];
    assert_eq!(ended, want, "{:?}", done.summary);
    for name in ["later", "later-sub", "first", "first-sub"] {
        assert!(mark.join(name).exists(), "{name} did not run");
    }
    let none = steps.iter().filter(|s| s.status == NotRun);
    for (step, need) in none.zip(["tool:cc", "tool:cc", "CC=./empty/cc"]) {
        let why = step.reason.as_deref().unwrap();
        let want = format!("needs {need}: no C compiler. Repair: ");
        assert!(why.starts_with(&want), "{why}");
        assert!(!mark.join(&step.name).exists(), "{} ran", step.name);
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn packed_reuse_is_private_to_the_opted_in_attempt() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().canonicalize().unwrap();
    let script = r#"#!/bin/sh
set -eu
if test "$REAL_CAP" = yes && cat "$STORE/lib" >/dev/null 2>&1; then exit 1; fi
if test "$1" = plain; then
    test -z "${HGL_AI_REUSE_DIR+x}"
    test ! -e "$TMPDIR/reuse"
    exit 0
fi
test "$CACHE" = "$HGL_AI_REUSE_DIR"
case "$CACHE" in /*) ;; *) exit 1 ;; esac
cd "$CACHE"
test ! -e "$OTHER"
case "$1" in
    fill)
        test ! -e "$KEY"
        mkdir .making-one
        printf one >.making-one/lib
        printf '%s' "$HGL_AI_BUILD_DIR" >.making-one/build
        mv .making-one "$KEY" ;;
    foreign) test ! -e "$KEY" ;;
    read | change | again)
        test "$(cat "$KEY/lib")" = one
        test "$(cat "$KEY/build")" != "$HGL_AI_BUILD_DIR"
        if test "$1" = change; then
            printf bad >"$KEY/lib"
            mkdir "$OTHER"
            printf bad >"$OTHER/lib"
        fi ;;
esac
"#;
    let key = "a".repeat(64);
    let other = "b".repeat(64);
    let real = std::env::var_os("HGL_AI_TEST_CAP").is_some();
    let serve = |name: &str, repo: &str, purpose: &str| {
        let root = host.join(name);
        let marks = root.join("marks");
        std::fs::create_dir_all(&marks).unwrap();
        let (ws, exec) = packed_fixture(&root, script, &marks);
        let mut text = format!("repo='{repo}'\n[[step]]\nname='suite'\nrun='tests/check {name}'\n");
        if name != "plain" {
            text.push_str("env={CACHE='${HGL_AI_REUSE_DIR}'}\n");
        }
        let run = json!({"kind":"release","purpose":purpose});
        let build =
            json!({"repo":repo,"purpose":purpose,"head":"a".repeat(40),"base_sha":"a".repeat(40)});
        let repo_id = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"demo"));
        let stored = host
            .join("test-reuse")
            .join(format!("{repo_id}-{key}"))
            .join("data");
        let opts = Options {
            reuse: Some(crate::lane::reuse::Store::new(
                &host, 3600, repo, &run, &build,
            )),
            release: true,
            times: 1,
            log_dir: root.clone(),
            env: vec![
                ("KEY".into(), key.clone()),
                ("OTHER".into(), other.clone()),
                ("STORE".into(), stored.display().to_string()),
                ("REAL_CAP".into(), if real { "yes" } else { "no" }.into()),
                ("HGL_AI_BUILD_DIR".into(), ws.build.clone()),
            ],
            ..Default::default()
        };
        let done = super::drive_at_width::<1>(
            &exec,
            &ws,
            &Recipe::parse(&text).unwrap(),
            &Default::default(),
            &opts,
            &Cancel::default(),
            &mut |_| {},
        );
        assert_eq!(
            done.summary.steps[0].status,
            StepStatus::Pass,
            "{name}: {:?}",
            done.summary
        );
        if !real {
            // The cap double records readable grants without enforcing them.
            for dir in stored.ancestors().take_while(|dir| dir.starts_with(&host)) {
                assert!(!dir.join("granted").exists(), "{name}: {}", dir.display());
            }
        }
        drop(exec);
        crate::lane::cleanup::task(&root).unwrap();
    };
    serve("fill", "demo", "artifact");
    serve("again", "demo", "release");
    serve("plain", "demo", "artifact");
    serve("foreign", "another", "artifact");
    serve("change", "demo", "ready");
    serve("read", "demo", "gate");
}
