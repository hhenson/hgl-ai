#[cfg(feature = "integration")]
#[test]
fn jetbrains_plugin_checks_the_jdk_banner() {
    use hgl_ai_builder::build::Platform;
    let r = Recipe::parse(include_str!(
        "../../tests/fixtures/recipes/hgl_jetbrains_plugin.toml"
    ))
    .unwrap();
    for name in ["gradle", "verifier-integration"] {
        assert_jdk_25_version_check(step_of(&r, name).run_for(Platform::Linux).unwrap());
    }
}

/// Libtest exits successfully even when an exact filter matches no test.
#[cfg(feature = "integration")]
#[test]
fn every_configured_sdk_sanitizer_sample_checks_the_passing_names() {
    use hgl_ai_builder::build::Platform;
    use std::{fs, process::Command};

    let recipe = Recipe::parse(include_str!(
        "../../tests/fixtures/recipes/hgl-compiler.toml"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tests = root.join("crates/hgl_cli/tests");
    fs::create_dir_all(tests.join("hgraph")).unwrap();
    fs::write(tests.join("hgraph.rs"), "").unwrap();
    fs::create_dir(root.join("hgraph-sdk-stub")).unwrap();
    fs::write(root.join("hgraph-sdk-stub/hgl-sdk.txt"), "").unwrap();
    fs::create_dir(root.join("bin")).unwrap();
    let cargo = root.join("bin/cargo");
    program::executable(
        &cargo,
        "#!/bin/sh\nprintf '%s' \"$OUTPUT\"\nexit \"$STATUS\"\n",
    );

    for (platform, step) in [
        (Platform::Linux, "sdk-sanitize"),
        (Platform::Macos, "macos-sdk-sanitize"),
    ] {
        let run = step_of(&recipe, step).run_for(platform).unwrap();
        let check = |output: &str, status: i32, expected: bool| {
            let result = Command::new("sh")
                .args(["-c", run])
                .current_dir(root)
                .env("HGL_SDK_HGRAPH_SDKS", root)
                .env("HGL_AI_HGRAPH_TAG", "stub")
                .env("HGL_SDK_HGRAPH_DEPS", root)
                .env("CMAKE_BUILD_PARALLEL_LEVEL", "8")
                .env("TMPDIR", root)
                .env("OUTPUT", output)
                .env("STATUS", status.to_string())
                .output()
                .unwrap();
            assert_eq!(result.status.success(), expected, "{step}: {result:?}");
            if status != 0 {
                assert_eq!(result.status.code(), Some(status), "{step}: {result:?}");
                assert_eq!(result.stdout, output.as_bytes(), "{step}: {result:?}");
            }
        };
        let gate = tests.join("hgraph/gate.txt");
        let passed = "test nested::two ... ok\ntest one ... ok\n";
        fs::write(&gate, "one\nnested::two").unwrap();
        check(passed, 0, true);
        check(passed, 1, false);
        check("test one ... ok\n", 137, false);
        check("test one ... ok\n", 0, false);
        check("test one ... ok\ntest other ... ok\n", 0, false);
        check("running 0 tests\n", 0, false);
        fs::write(&gate, "").unwrap();
        check(passed, 0, false);
        fs::remove_file(&gate).unwrap();
        check("running 0 tests\n", 0, false);
        check(passed, 0, true);
    }
}

/// hgl-ai#1742: against a real tree, the files nothing names are listed by
/// `unnamed_files_args`, and a change to one is found by the pathspecs the planner
/// uses; a file a step's `paths` or an `inert` pattern names is in neither.
#[test]
#[cfg(feature = "integration")]
fn unnamed_files_are_listed_and_found_by_git() {
    let recipe = |inert: &str| {
        Recipe::parse(&format!(
            "repo = \"demo\"\n{inert}\n[[step]]\nname = \"lib\"\nrun = \"true\"\npaths = [\"src/**\", \"Cargo.lock\"]\n[[step]]\nname = \"docs\"\nrun = \"true\"\npaths = [\"docs/*.md\"]\n"
        ))
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| git_in(dir.path(), args);
    git(&["init", "-q"]);
    let files = [
        "src/a.rs",
        "src/deep/b.rs",
        "Cargo.lock",
        "docs/a.md",
        "docs/deep/b.md",
        "CHANGELOG.md",
        "notes/x/y.md",
        "README.md",
        "tools/run.sh",
    ];
    for f in files {
        let p = dir.path().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, f).unwrap();
    }
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);
    let unnamed = |r: &Recipe| {
        let args: Vec<_> = r.unnamed_files_args();
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let (_, out) = git(&args);
        String::from_utf8(out)
            .unwrap()
            .split('\0')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // `docs/*.md` stays within one component, so docs/deep/b.md is not named.
    let plain = recipe("");
    assert_eq!(
        unnamed(&plain),
        [
            "CHANGELOG.md",
            "README.md",
            "docs/deep/b.md",
            "notes/x/y.md",
            "tools/run.sh"
        ]
    );
    let inert = recipe(
        "inert = [\"CHANGELOG.md\", \"notes/**\", \"README.md\", \"docs/deep/**\", \"tools\"]",
    );
    assert!(unnamed(&inert).is_empty(), "{:?}", unnamed(&inert));
    assert_eq!(
        inert.named_patterns().unwrap().len(),
        3 + 5,
        "paths of every step and every inert pattern"
    );
    assert_eq!(plain.named_patterns(), None);

    // A change is unnamed exactly when it touches a file the list above holds.
    let changed = |r: &Recipe, f: &str| {
        let p = dir.path().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "changed").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", f]);
        let specs = hgl_ai_builder::recipe::unnamed_pathspecs(&r.every_named_pattern());
        let mut args = vec!["diff", "--quiet", "--no-renames", "HEAD~1", "HEAD", "--"];
        args.extend(specs.iter().map(String::as_str));
        git(&args).0 == 1
    };
    for (f, is_unnamed) in [
        ("src/a.rs", false),
        ("src/deep/b.rs", false),
        ("Cargo.lock", false),
        ("docs/a.md", false),
        ("CHANGELOG.md", false),
        ("notes/x/y.md", false),
        ("docs/deep/b.md", false),
        ("tools/run.sh", false),
        ("new/file.txt", true),
        ("docs/a.txt", true),
    ] {
        assert_eq!(changed(&inert, f), is_unnamed, "{f}");
    }
    // A deleted unnamed file counts, as does one moved out of a named path.
    git(&["rm", "-q", "README.md"]);
    git(&["commit", "-q", "-m", "rm"]);
    let specs = hgl_ai_builder::recipe::unnamed_pathspecs(&plain.every_named_pattern());
    let mut args = vec!["diff", "--quiet", "--no-renames", "HEAD~1", "HEAD", "--"];
    args.extend(specs.iter().map(String::as_str));
    assert_eq!(git(&args).0, 1);
}

#[cfg(feature = "integration")]
#[test]
fn hgl_ai_shared_rust_inputs_select_the_test_step() {
    check_shared_rust_inputs();
}

#[cfg(feature = "integration")]
#[test]
fn hgl_ai_shared_rust_inputs_select_the_test_step_with_git_exclusions() {
    use hgl_ai_builder::build::Platform;
    let mut r = Recipe::parse(include_str!("../../tests/fixtures/recipes/hgl-ai.toml")).unwrap();
    r.steps.retain(|s| s.name == "test");
    // The planner excludes both a named input and an inert path from the
    // unnamed-file fallback. Only the input matches the step itself.
    r.inert = Some(vec!["docs/guide.md".into()]);
    assert_eq!(selected(&r, Platform::Linux, &["Cargo.lock"]), ["test"]);
    assert!(selected(&r, Platform::Linux, &["docs/guide.md"]).is_empty());
    assert_eq!(selected(&r, Platform::Linux, &["unknown"]), ["test"]);
}
