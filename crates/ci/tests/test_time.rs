#![cfg(feature = "integration-tests")]

#[path = "support/git.rs"]
mod git;
mod support;

use support::{Fixture, assert_output};

const BASE: &str = "ci/test-time-baseline.tsv";
const COMMAND: &str = "test-time";

#[test]
fn cargo_required_features_gate_roots_but_not_modules_shared_with_unit_tests() {
    let repo = Fixture::new();
    repo.init();
    repo.write("Cargo.toml", "[workspace]\nmembers = ['crates/demo']\n");
    repo.write(
        "crates/demo/Cargo.toml",
        r#"
[package]
name = "demo"
version = "0.1.0"
[features]
integration-tests = []
[[test]]
name = "live"
required-features = ["integration-tests"]
[[test]]
name = "unit"
path = "tests/custom/root.rs"
"#,
    );
    repo.write("crates/demo/src/lib.rs", "");
    repo.write(
        "crates/demo/tests/live.rs",
        "mod private;\nmod shared;\nfn live() { Command::new(\"live\"); }",
    );
    repo.write(
        "crates/demo/tests/custom/root.rs",
        "#[path = \"../shared/mod.rs\"]\nmod shared;\n",
    );
    for dir in ["private", "shared"] {
        repo.write(
            &format!("crates/demo/tests/{dir}/mod.rs"),
            "fn run() { Command::new(\"helper\"); }",
        );
    }
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        "process\tcrates/demo/tests/shared/mod.rs\t1\tTODO\n"
    );
}

#[test]
fn default_features_enable_an_external_target_and_its_modules_only() {
    let repo = Fixture::new();
    repo.init();
    repo.write("Cargo.toml", "[workspace]\nmembers = ['crates/demo']\n");
    repo.write(
        "crates/demo/Cargo.toml",
        r#"
[package]
name = "demo"
version = "0.1.0"
[features]
default = ["fixtures"]
fixtures = ["integration-tests"]
integration-tests = []
other = []
[[test]]
name = "external"
path = "../../fixtures/check.rs"
required-features = ["integration-tests"]
[[test]]
name = "disabled"
required-features = ["other"]
"#,
    );
    repo.write("crates/demo/src/lib.rs", "");
    repo.write(
        "crates/demo/tests/disabled.rs",
        "fn disabled() { Command::new(\"unused\"); }",
    );
    repo.write("fixtures/check.rs", "#![cfg(feature = \"integration-tests\")]\nmod helper;\nfn test() { Command::new(\"test\"); }");
    repo.write(
        "fixtures/helper.rs",
        "fn helper() { Command::new(\"helper\"); }",
    );
    repo.write(
        "fixtures/unrelated.rs",
        "fn other() { Command::new(\"other\"); }",
    );
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        "process\tfixtures/check.rs\t1\tTODO\nprocess\tfixtures/helper.rs\t1\tTODO\n"
    );
}

#[test]
fn default_feature_does_not_hide_tests_in_a_shared_module() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "Cargo.toml",
        r#"
[package]
name = "demo"
version = "0.1.0"
[features]
default = ["fixtures"]
fixtures = []
"#,
    );
    repo.write(
        "src/lib.rs",
        r#"
#[cfg(any(test, feature = "fixtures"))]
mod tests {
    #[test]
    fn inline() { std::process::Command::new("demo").status().unwrap(); }
}
"#,
    );
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(stdout, "process\tsrc/lib.rs\t1\tTODO\n");
}

#[test]
fn resolved_features_reach_inline_tests_and_repository_root_modules() {
    let repo = Fixture::new();
    repo.init();
    repo.write("Cargo.toml", "[workspace]\nmembers = ['crates/demo']\n");
    repo.write(
        "crates/demo/Cargo.toml",
        r#"
[package]
name = "demo"
version = "0.1.0"
[features]
default = ["integration-tests", "fixtures"]
integration-tests = []
fixtures = []
[[test]]
name = "external"
path = "../../check.rs"
"#,
    );
    repo.write(
        "crates/demo/src/lib.rs",
        r#"
mod detail;
#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    #[test]
    fn inline() { Command::new("inline"); }
}
"#,
    );
    repo.write(
        "crates/demo/src/detail.rs",
        r#"
#[cfg(all(test, feature = "fixtures"))]
#[test]
fn submodule() { Command::new("nested"); }
"#,
    );
    repo.write("check.rs", "mod helper;\nmod nested;\n");
    for path in ["helper.rs", "nested/mod.rs"] {
        repo.write(path, "fn run() { Command::new(\"helper\"); }");
    }
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        concat!(
            "process\tcrates/demo/src/detail.rs\t1\tTODO\n",
            "process\tcrates/demo/src/lib.rs\t1\tTODO\n",
            "process\thelper.rs\t1\tTODO\n",
            "process\tnested/mod.rs\t1\tTODO\n",
        )
    );
}

#[test]
fn counts_unit_calls_and_holds_the_baseline_exactly() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "crates/demo/src/lib.rs",
        r#"
fn production() { std::thread::sleep(nap); }
#[cfg(test)]
mod tests {
    fn unit() {
        std::thread::sleep(nap);
        std::time::Instant::now();
        Command::new("echo");
        TestHub::try_start();
        HubOptions::default().start();
    }
}
"#,
    );
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        concat!(
            "sleep\tcrates/demo/src/lib.rs\t1\tTODO\n",
            "clock\tcrates/demo/src/lib.rs\t1\tTODO\n",
            "process\tcrates/demo/src/lib.rs\t1\tTODO\n",
            "hub\tcrates/demo/src/lib.rs\t2\tTODO\n",
        )
    );
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["lib.rs:6: sleep counted 1 with no baseline entry"],
    );
    repo.write(BASE, &stdout.replace("TODO", "fixture"));
    assert_output(
        repo.check(COMMAND, &[]),
        0,
        &["sleep 1, clock 1, process 1, hub 2"],
    );
    repo.write(
        BASE,
        &stdout.replace(
            "hub\tcrates/demo/src/lib.rs\t2",
            "hub\tcrates/demo/src/lib.rs\t1",
        ),
    );
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["baseline hub 1, counted 2; a rise is rejected"],
    );
    repo.write(
        BASE,
        &stdout.replace(
            "hub\tcrates/demo/src/lib.rs\t2",
            "hub\tcrates/demo/src/lib.rs\t3",
        ),
    );
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["baseline hub 3, counted 2; lower the entry"],
    );
    repo.write(BASE, &format!("{stdout}{stdout}"));
    assert_output(repo.check(COMMAND, &[]), 2, &["duplicate sleep entry"]);
    repo.write(BASE, "sleep\tcrates/demo/tests/gone.rs\t1\told fixture\n");
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["gone.rs: baseline sleep entry 1 is stale"],
    );
}

#[test]
fn resolves_inline_paths_and_test_binary_roots_and_masks_integration() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "crates/demo/src/lib.rs",
        r#"
#[cfg(test)]
#[path = "side/../suite"]
mod tests {
    mod unit;
    #[cfg(all(feature = "integration-tests", unix))]
    mod live;
}
"#,
    );
    let unit = "crates/demo/src/suite/unit.rs";
    repo.write(
        unit,
        r#"
use tokio::time::Instant;
#[tokio::test(start_paused = true)]
async fn paused() { timeout(window, task).await; Instant::now(); }
#[cfg(any(feature = "integration-tests", all(unix, feature = "integration-tests")))]
fn live() { Command::new("unused"); }
fn unit() { tokio::time::Instant::now(); std::time::Instant::now(); }
"#,
    );
    repo.write(
        "crates/demo/src/suite/live.rs",
        "fn live() { TestHub::start(); }",
    );
    repo.write("crates/demo/tests/root.rs", "mod sidecar;\n");
    repo.write(
        "crates/demo/tests/sidecar.rs",
        "fn sidecar() { Command::new(\"helper\"); }",
    );
    repo.write(
        "crates/demo/tests/live.rs",
        "#![cfg(feature = \"integration-tests\")]\nfn live() { TestHub::start(); }",
    );
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        format!("clock\t{unit}\t1\tTODO\nprocess\tcrates/demo/tests/sidecar.rs\t1\tTODO\n")
    );
}

#[test]
fn counts_platform_unit_modules_and_excludes_platform_integration() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "crates/demo/src/lib.rs",
        r#"
#[cfg(unix)]
fn production() { Command::new("production"); }
#[cfg(not(unix))]
fn elsewhere() { Command::new("production"); }
#[cfg(all(test, unix))]
mod unix_unit;
#[cfg(all(test, target_os = "macos"))]
mod macos_unit { fn unit() { Command::new("unit"); } }
#[cfg(all(test, feature = "integration-tests", unix))]
mod live;
#[cfg(all(unix, feature = "integration-tests"))]
fn live_case() { Command::new("live"); }
"#,
    );
    let unit = "crates/demo/src/unix_unit.rs";
    repo.write(unit, "fn unit() { Command::new(\"unit\"); }\n");
    repo.write(
        "crates/demo/src/live.rs",
        "fn live() { Command::new(\"live\"); }\n",
    );
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        format!("process\tcrates/demo/src/lib.rs\t1\tTODO\nprocess\t{unit}\t1\tTODO\n")
    );
}

#[test]
fn reads_stacked_integration_gates_trailing_commas_and_the_unix_family() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "crates/demo/src/lib.rs",
        r#"
#[cfg(feature = "integration-tests")]
#[cfg(all(test, unix))]
mod live_above { fn live() { Command::new("live"); } }
#[cfg(all(test, unix))]
#[cfg(feature = "integration-tests")]
mod live_below { fn live() { Command::new("live"); } }
#[cfg(feature = "integration-tests")]
#[cfg(all(test, unix))]
mod file_above;
#[cfg(all(test, unix))]
#[cfg(feature = "integration-tests")]
mod file_below;
#[cfg(all(
    test,
    any(
        feature = "integration-tests",
    ),
))]
mod live_trailing { fn live() { Command::new("live"); } }
#[cfg(
    all(
        test,
        unix,
    ),
)]
mod trailing;
#[cfg(all(test, target_family = "unix"))]
mod family { fn unit() { Command::new("unit"); } }
"#,
    );
    for name in ["file_above", "file_below"] {
        repo.write(
            &format!("crates/demo/src/{name}.rs"),
            "fn live() { Command::new(\"live\"); }\n",
        );
    }
    let unit = "crates/demo/src/trailing.rs";
    repo.write(unit, "fn unit() { Command::new(\"unit\"); }\n");
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        format!("process\tcrates/demo/src/lib.rs\t1\tTODO\nprocess\t{unit}\t1\tTODO\n")
    );
}

#[test]
fn an_integration_gate_masks_only_what_it_attributes() {
    let tests = "#[cfg(test)]\nmod tests { fn unit() { std::process::Command::new(\"x\"); } }\n";
    let gate = "#[cfg(feature = \"integration-tests\")]";
    let counted = "process\tcrates/demo/src/lib.rs\t1\tTODO\n";
    for (above, expected) in [
        (
            format!("#![doc = \"demo\"]\n{gate}\nmod live {{}}\n"),
            counted,
        ),
        (format!("/*\n{gate}\n*/\n"), counted),
        (format!("const GATE: &str = r#\"\n{gate}\n\"#;\n"), counted),
        (
            "#![doc = \"demo\"]\n#![cfg(feature = \"integration-tests\")]\n".to_owned(),
            "\n",
        ),
    ] {
        let repo = Fixture::new();
        repo.init();
        repo.write("crates/demo/src/lib.rs", &format!("{above}{tests}"));
        repo.stage();
        let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
        assert_eq!(stdout, expected, "{above}");
    }
}

#[test]
fn a_gate_on_a_comments_closing_line_leaves_the_comment_closed() {
    let repo = Fixture::new();
    repo.init();
    let gated = r#"
/*
*/ #[cfg(feature = "integration-tests")]
fn live() { Command::new("live"); }
fn unit() { Command::new("unit"); }
"#;
    repo.write(
        "crates/demo/src/lib.rs",
        &format!("#[cfg(test)]\nmod tests {{{gated}}}\n"),
    );
    repo.write("crates/demo/tests/root.rs", gated);
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        "process\tcrates/demo/src/lib.rs\t1\tTODO\nprocess\tcrates/demo/tests/root.rs\t1\tTODO\n"
    );
}

#[test]
fn unit_cfg_selection_ignores_comments_and_literals_and_braces_in_literals() {
    let counted = "process\tcrates/demo/src/lib.rs\t1\tTODO\n";
    let none = "\n";
    for (name, source, expected) in [
        (
            "block comment",
            r#"
/*
#[cfg(test)]
*/
fn production() { Command::new("production"); }
"#,
            none,
        ),
        (
            "raw string literal",
            r##"
const FIXTURE: &str = r#"
#[cfg(test)]
fn fake() { Command::new("fake"); }
"#;
fn production() { Command::new("production"); }
"##,
            none,
        ),
        (
            "quoted string literal",
            r#"
const FIXTURE: &str = "
#[cfg(test)]
fn fake() { Command::new(\"fake\"); }
";
fn production() {
    let _ = "
#[cfg(test)]
";
    Command::new("production");
}
"#,
            none,
        ),
        (
            "closing braces in literals",
            r#"
#[cfg(test)]
mod tests {
    fn literals() { let _ = ("}", '}'); }
    fn unit() { Command::new("unit"); }
}
"#,
            counted,
        ),
        (
            "opening string brace in literal",
            r#"
mod outer {
    #[cfg(test)]
    fn unit() { let _ = "{"; }
    fn production() { Command::new("production"); }
}
"#,
            none,
        ),
        (
            "opening char brace in literal",
            r#"
mod outer {
    #[cfg(test)]
    fn unit() { let _ = '{'; }
    fn production() { Command::new("production"); }
}
"#,
            none,
        ),
        (
            "top-level opening brace in literal does not drop test module",
            r#"
#[cfg(test)]
mod tests {
    fn literal() { let _ = "{"; }
    fn unit() { Command::new("unit"); }
}
"#,
            counted,
        ),
        (
            "platform target_os with comment and literal brace",
            r#"
#[cfg(/* platform */ all(test, target_os = "macos"))]
mod macos_unit {
    fn literal() { let _ = "}"; }
    fn unit() { Command::new("macos"); }
}
"#,
            counted,
        ),
        (
            "platform target_family with literal brace",
            r#"
#[cfg(all(test, target_family = "unix"))]
fn unix_unit() {
    let _ = "}";
    Command::new("unix");
}
"#,
            counted,
        ),
        (
            "cfg on block comment closing line",
            r#"
/*
*/ #[cfg(test)]
fn after_comment() { Command::new("after"); }
"#,
            counted,
        ),
    ] {
        let repo = Fixture::new();
        repo.init();
        repo.write("crates/demo/src/lib.rs", source);
        repo.stage();
        let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
        assert_eq!(stdout, expected, "{name}");
    }
}

#[test]
fn named_watchdogs_are_ignored() {
    let repo = Fixture::new();
    repo.init();
    repo.write("crates/roles/src/lib.rs", "#[cfg(test)]\nmod tests;\n");
    repo.write(
        "crates/roles/src/tests.rs",
        "fn join_paused() { std::thread::sleep(nap); }\nfn real() { std::thread::sleep(nap); }\n",
    );
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["tests.rs:2: sleep counted 1"],
    );
}
