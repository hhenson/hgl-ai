//! The recipes this repository keeps (`recipes/*.toml`) parse and validate, as
//! `hgl-ai build recipe import` would check them.

use hgl_ai_build::recipe::Recipe;

#[test]
fn every_recipe_here_validates() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "toml") {
            let text = std::fs::read_to_string(&p).unwrap();
            let r = Recipe::parse(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            r.validate()
                .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            n += 1;
        }
    }
    assert!(n >= 3, "{n} recipes");
}

#[test]
fn compiler_job_budgets_follow_the_platform() {
    use hgl_ai_proto::build::Platform;
    let r = Recipe::parse(include_str!("../../../recipes/hgl-compiler.toml")).unwrap();
    // Per-job MiB, working budget MiB and enforced GiB. Include the tools
    // that share the build groups and the nightly replacements.
    let shared = [
        ("fmt", 128, 256, 2),
        ("clippy", 512, 6144, 8),
        ("check-analyser-layers", 512, 3072, 4),
        ("test", 448, 5376, 8),
        ("test-full", 512, 6144, 8),
    ];
    // All platforms run the list checks first. Linux also checks changed pins.
    let early = [
        ("check-lists", 448, 5376, 8),
        ("check-lists-pins", 448, 5376, 8),
    ];
    let linux = [
        ("runtime-plain", 1024, 10240, 14),
        ("runtime-plain-test", 128, 1024, 2),
        ("runtime-sanitize", 1536, 12288, 14),
        ("runtime-sanitize-test", 256, 1024, 2),
        ("sdk-plain", 768, 15360, 26),
        ("sdk-full", 768, 15360, 20),
        ("sdk-sanitize", 1024, 20480, 29),
        ("sdk-sanitize-full", 1536, 30720, 44),
        ("build-tool-test", 512, 3072, 4),
        ("core-cases", 1024, 9216, 11),
        ("core-doc-examples", 1280, 6144, 8),
    ];
    let mac = [
        ("macos-runtime-plain", 768, 9216, 12),
        ("macos-runtime-plain-test", 128, 1024, 2),
        ("macos-runtime-sanitize", 1280, 12800, 16),
        ("macos-runtime-sanitize-test", 256, 1024, 2),
        ("macos-sdk-plain", 1280, 15360, 20),
        ("macos-sdk-full", 1280, 15360, 20),
        ("macos-core-cases", 1024, 12288, 16),
        ("macos-sdk-sanitize", 2816, 28160, 36),
        ("macos-sdk-sanitize-full", 2816, 28160, 36),
        ("macos-core-cases-sanitize", 2816, 28160, 36),
    ];
    for (platform, native) in [
        (Platform::Linux, &linux[..]),
        (Platform::Macos, &mac[..]),
        (Platform::Windows, &[]),
    ] {
        let plan = r.plan(platform, None).unwrap();
        let early: &[_] = match platform {
            Platform::Linux => &early,
            _ => &early[..1],
        };
        let expected = shared[..1].iter().chain(early).chain(&shared[1..]);
        assert_eq!(plan.len(), shared.len() + early.len() + native.len());
        for (s, &(name, job, budget, cap)) in plan.iter().zip(expected.chain(native)) {
            assert_eq!(s.name, name);
            assert_eq!(s.memory_per_job_mib, Some(job), "{name}");
            assert_eq!(s.job_budget_mib, Some(budget), "{name}");
            assert_eq!(s.memcap_gb, Some(cap), "{name}");
            assert!((u64::from(budget) << 20) < s.memcap_bytes(), "{name}");
            assert!(budget >= job, "{name}");
        }
    }
}

fn hgraph() -> Recipe {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgraph.toml");
    Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[test]
fn sdk_consumers_pin_the_installer_and_offline_date_source() {
    let release = hgraph();
    let date = release.sources.iter().find(|s| s.name == "date").unwrap();
    for text in [
        include_str!("../../../recipes/hgl-compiler.toml"),
        include_str!("../../../recipes/hgl_core.toml"),
        include_str!("../../../recipes/hgl_std.toml"),
    ] {
        let recipe = Recipe::parse(text).unwrap();
        assert_eq!(recipe.env["HGL_HGRAPH_REPO"], release.repo);
        hgl_ai_proto::check_head(&recipe.env["HGL_HGRAPH_SCRIPTS_TREE"]).unwrap();
        assert_eq!(
            recipe.env["HGL_HGRAPH_TAG_FILE"],
            if recipe.repo == "hgl-compiler" {
                "HGRAPH_TAG"
            } else {
                "compiler:HGRAPH_TAG"
            }
        );
        assert!(recipe.sources.contains(date));
        assert!(
            recipe
                .git_dependencies
                .iter()
                .any(|dep| dep.name == "compiler" && dep.repo == "hgl-compiler")
        );
    }
}

/// hgl-ai#976: the plugin's gate is the four Gradle tasks on JDK 25. The recipe
/// sets `JAVA_HOME` from the builder account's stable user-local install, so the
/// builder needs no service environment or `[builder.sdk]` entry.
/// hgl-ai#978: a compiler step runs the plugin's tracked compiler script and
/// leaves `HGL_TEST_CLI`, `HGL_HGRAPH_SDK` and `HGL_HGRAPH_DEPS` for the Gradle
/// step, which is what makes the four opt-in process classes run.
/// hgl-ai#1331: two more steps regenerate the parser and documentation fixtures
/// and reject stale tracked outputs, with documentation reusing that compiler.
#[test]
fn jetbrains_plugin_recipe_runs_the_linux_gate() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../recipes/hgl_jetbrains_plugin.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    assert_eq!(r.repo, "hgl_jetbrains_plugin");
    let plan = r.plan(Platform::Linux, None).unwrap();
    assert_eq!(
        plan.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        [
            "compiler",
            "parser-fixtures",
            "documentation-fixture",
            "gradle",
            "verifier-integration"
        ]
    );

    let compiler = plan[0].run_for(Platform::Linux).unwrap();
    assert!(
        compiler.contains("tools/build_test_compiler.sh"),
        "{compiler}"
    );
    assert!(compiler.contains("tools/test-compiler.pin"), "{compiler}");
    assert!(
        compiler.contains("HGL_AI_BUILD_DIR/hgl-test-compiler.env"),
        "{compiler}"
    );
    assert!(
        compiler.contains(r#"CARGO_TARGET_DIR="$dest/target""#),
        "{compiler}"
    );
    let needs = plan[0].needs();
    for tool in ["cargo", "git", "g++-15", "micromamba"] {
        assert!(
            needs
                .iter()
                .any(|n| matches!(n, Need::Tool(t) if t == tool)),
            "compiler does not need tool:{tool}"
        );
    }

    let parser = plan[1].run_for(Platform::Linux).unwrap();
    assert!(parser.contains("tools/refresh_test_data.sh"), "{parser}");
    assert!(
        parser.contains(r#"test -z "$(git status --porcelain -- src/test/testData/parser)""#),
        "{parser}"
    );
    for tool in ["python3", "git"] {
        assert!(
            plan[1]
                .needs()
                .iter()
                .any(|n| matches!(n, Need::Tool(t) if t == tool)),
            "parser-fixtures does not need tool:{tool}"
        );
    }

    let documentation = plan[2].run_for(Platform::Linux).unwrap();
    assert!(
        documentation
            .contains(r#"python3 tools/refresh_doc_fixture.py "$HGL_AI_BUILD_DIR/test-compiler""#),
        "{documentation}"
    );
    assert!(
        documentation.contains("git diff --exit-code -- src/test/testData/documentation"),
        "{documentation}"
    );
    assert!(
        plan[2]
            .needs()
            .iter()
            .any(|n| matches!(n, Need::Step(s) if s == "compiler")),
        "documentation-fixture does not need the compiler step"
    );

    let run = plan[3].run_for(Platform::Linux).unwrap();
    assert!(
        run.contains("HGL_AI_BUILD_DIR/hgl-test-compiler.env"),
        "{run}"
    );
    assert!(
        run.contains("export HGL_TEST_CLI HGL_HGRAPH_SDK HGL_HGRAPH_DEPS"),
        "{run}"
    );
    assert!(run.contains(r#"PATH="$deps/bin:$PATH""#), "{run}");
    assert!(
        run.lines().any(
            |l| l.trim() == "./gradlew --no-daemon test testRustRover buildPlugin verifyPlugin"
        ),
        "{run}"
    );
    assert!(
        plan[3]
            .needs()
            .iter()
            .any(|n| matches!(n, Need::Step(s) if s == "compiler")),
        "gradle does not need the compiler step"
    );

    let verifier = plan[4];
    assert!(!verifier.applies(Platform::Macos));
    assert_eq!(verifier.needs(), [Need::Tool("python3".into())]);
    let probe = verifier.run_for(Platform::Linux).unwrap();
    for script in [run, probe] {
        assert!(
            script.contains(r#"JAVA_HOME="${HGL_SDK_JAVA:-$HOME/.jdks/temurin-25}""#),
            "{script}"
        );
        assert!(script.contains(r#"*'"25"'*|*'"25.'*)"#), "{script}");
    }
    assert!(probe.contains("python3 -m unittest discover -s tools/integration -p 'test_*.py'"));

    assert_eq!(
        verifier.paths.as_deref().unwrap(),
        &[
            "build.gradle.kts",
            "settings.gradle.kts",
            "gradle.properties",
            "gradlew",
            "gradle/wrapper/**",
            "tools/integration/**",
            "recipes/hgl_jetbrains_plugin.toml",
            ".github/workflows/ci.yml",
        ]
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn jetbrains_plugin_checks_the_jdk_banner() {
    use hgl_ai_proto::build::Platform;
    let r = Recipe::parse(include_str!("../../../recipes/hgl_jetbrains_plugin.toml")).unwrap();
    for name in ["gradle", "verifier-integration"] {
        assert_jdk_25_version_check(step_of(&r, name).run_for(Platform::Linux).unwrap());
    }
}

#[cfg(feature = "integration-tests")]
fn assert_jdk_25_version_check(script: &str) {
    let start = "case \"$version\" in\n";
    let (_, arms) = script.split_once(start).unwrap();
    let (arms, _) = arms.split_once("\nesac").unwrap();
    let check = format!("{start}{arms}\nesac");

    for (banner, expected_exit) in [
        (r#"openjdk version "25" 2025-09-16"#, 0),
        (r#"openjdk version "25.0.1" 2025-10-21"#, 0),
        (r#"openjdk version "26.0.1" 2026-04-21"#, 1),
    ] {
        let result = std::process::Command::new("sh")
            .args(["-c", &check])
            .env("version", banner)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(expected_exit),
            "{banner}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

/// hgl-ai#1101 (owner ruling, 5 Dec): the recipe requires the release wheel, its Python
/// 3.12 suite and the extension wheels on every platform (the extensions tested on
/// Linux only), the Linux source distributions and the AddressSanitizer steps. The
/// plain C++ ctest steps and the builds that only fed them are gone. Each plan is
/// exactly what remains, and no step runs ctest outside the sanitizer one.
#[test]
fn hgraph_plans_are_the_wheels_and_the_sanitizer() {
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let names = |p| {
        r.plan(p, None)
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(Platform::Linux),
        [
            "deps",
            "asan-configure",
            "asan-build",
            "asan-test",
            "wheel",
            "wheel-test",
            "ext-env",
            "ext-kafka",
            "ext-analytics",
            "ext-web",
            "ext-persistence",
            "ext-test-kafka",
            "ext-test-analytics",
            "ext-test-web",
            "ext-test-persistence"
        ]
    );
    assert_eq!(
        names(Platform::Macos),
        [
            "wheel-macos",
            "wheel-test-macos",
            "ext-env-macos",
            "ext-kafka-macos",
            "ext-analytics-macos",
            "ext-web-macos",
            "ext-persistence-macos"
        ]
    );
    assert_eq!(
        names(Platform::Windows),
        [
            "msvc-helpers",
            "msvc-checks",
            "wheel-msvc",
            "wheel-test-msvc",
            "ext-env-msvc",
            "ext-kafka-msvc",
            "ext-analytics-msvc",
            "ext-web-msvc",
            "ext-persistence-msvc"
        ]
    );
    for s in &r.steps {
        for p in [Platform::Linux, Platform::Macos, Platform::Windows] {
            if let Some(run) = s.run_for(p).filter(|_| s.applies(p)) {
                assert_eq!(
                    run.contains("ctest "),
                    s.name == "asan-test",
                    "{}: only the sanitizer step runs ctest",
                    s.name
                );
            }
        }
    }
    assert!(
        r.sources.iter().all(|s| s.name != "catch2"),
        "Catch2 only served the removed tests"
    );
}

/// hgl-ai#692 review: Linux steps use the cmake and ninja `deps` provisions, so no
/// Linux step may need them on the host PATH (that made `asan-configure` not-run on a
/// host without them). macOS checks its host tools; no other platform has `deps`.
#[test]
fn hgraph_linux_steps_need_no_host_cmake_or_ninja() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let host_tool = |s: &hgl_ai_build::Step| {
        s.needs()
            .into_iter()
            .any(|n| matches!(&n, Need::Tool(t) if t == "cmake" || t == "ninja"))
    };
    let linux = r.plan(Platform::Linux, None).unwrap();
    assert_eq!(linux.first().map(|s| s.name.as_str()), Some("deps"));
    for s in &linux {
        assert!(
            !host_tool(s),
            "linux step {} needs host cmake or ninja",
            s.name
        );
    }
    let mac = r.plan(Platform::Macos, None).unwrap();
    let wheel = mac.iter().find(|s| s.name == "wheel-macos").unwrap();
    assert!(host_tool(wheel), "macos: wheel-macos checks host tools");
    for p in [Platform::Macos, Platform::Windows] {
        let plan = r.plan(p, None).unwrap();
        assert!(plan.iter().all(|s| s.name != "deps"), "{p}: no deps step");
    }
}

/// hgl-ai#636: win128 found no C++ compiler: a step started outside the Visual Studio
/// developer environment. The wheel build runs cmake itself, so the Windows wheel step
/// adopts the environment the builder's wrapper prints, and never runs plain cmake.
#[test]
fn hgraph_windows_wheel_enters_the_msvc_environment() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let wheel = step_of(&r, "wheel-msvc");
    let run = wheel.run_for(Platform::Windows).unwrap();
    let env = run.find("\nAdopt\n").expect("adopts it");
    let build = run.find("-m build --wheel").expect("builds the wheel");
    assert!(env < build, "the environment is adopted before the build");
    assert!(
        !run.contains("ctest ") && !run.starts_with("cmake "),
        "{run}"
    );
    let helpers = step_of(&r, "msvc-helpers")
        .run_for(Platform::Windows)
        .unwrap();
    assert!(
        helpers.contains("msvc-cmake.cmd -E environment"),
        "{helpers}"
    );
    assert!(wheel.needs().contains(&Need::Tool("msvc-cmake".into())));
}

/// Libtest exits successfully even when an exact filter matches no test.
#[cfg(feature = "integration-tests")]
#[test]
fn every_configured_sdk_sanitizer_sample_checks_the_passing_names() {
    use hgl_ai_proto::build::Platform;
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    let recipe = Recipe::parse(include_str!("../../../recipes/hgl-compiler.toml")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tests = root.join("crates/hgl_cli/tests");
    fs::create_dir_all(tests.join("hgraph")).unwrap();
    fs::write(tests.join("hgraph.rs"), "").unwrap();
    fs::create_dir(root.join("hgraph-sdk-stub")).unwrap();
    fs::write(root.join("hgraph-sdk-stub/hgl-sdk.txt"), "").unwrap();
    fs::create_dir(root.join("bin")).unwrap();
    let cargo = root.join("bin/cargo");
    fs::write(
        &cargo,
        r#"#!/bin/sh
[ "$CMAKE_BUILD_PARALLEL_LEVEL" = "$EXPECTED_NATIVE_JOBS" ] || exit 91
case " $* " in
    *" --test-threads=$EXPECTED_CASES "*) ;;
    *) exit 92 ;;
esac
printf '%s' "$OUTPUT"
exit "$STATUS"
"#,
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();

    for (platform, step, jobs, cases, native_jobs) in [
        (Platform::Linux, "sdk-sanitize", "24", "8", "3"),
        (Platform::Macos, "macos-sdk-sanitize", "10", "10", "1"),
        (Platform::Macos, "macos-sdk-sanitize", "24", "24", "1"),
    ] {
        let run = step_of(&recipe, step).run_for(platform).unwrap();
        let check = |output: &str, status: i32, expected: bool| {
            let result = Command::new("sh")
                .args(["-c", run])
                .current_dir(root)
                .env("HGL_SDK_HGRAPH_SDKS", root)
                .env("HGL_AI_HGRAPH_TAG", "stub")
                .env("HGL_SDK_HGRAPH_DEPS", root)
                .env("CMAKE_BUILD_PARALLEL_LEVEL", jobs)
                .env("EXPECTED_CASES", cases)
                .env("EXPECTED_NATIVE_JOBS", native_jobs)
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

#[test]
fn hgl_compiler_checks_layers_only_for_analyser_pull_requests() {
    use hgl_ai_build::recipe::StepTrigger;
    use hgl_ai_proto::build::Platform;

    let recipe = Recipe::parse(include_str!("../../../recipes/hgl-compiler.toml")).unwrap();
    let step = step_of(&recipe, "check-analyser-layers");
    assert!(step.requires_base());
    assert_eq!(step.on.as_deref(), Some(&[StepTrigger::PullRequest][..]));
    for platform in [Platform::Linux, Platform::Macos, Platform::Windows] {
        for (path, expected) in [
            ("crates/hgl_analyser/layers.toml", true),
            ("crates/hgl_analyser/src/values/calls.rs", true),
            ("crates/hgl_analyser/tests/layers.rs", true),
            ("crates/hgl_parser/src/lib.rs", false),
        ] {
            assert_eq!(
                selected(&recipe, platform, &[path]).contains(&step.name),
                expected,
                "{platform} {path}"
            );
        }
        let run = step.run_for(platform).unwrap();
        assert!(run.contains("HGL_AI_BASE_SHA") && run.contains("git merge-base HEAD"));
        assert!(run.contains(":crates/hgl_analyser/layers.toml"));
        assert!(run.contains(
            "cargo run --locked --quiet -p hgl_build_tool -- check-analyser-layers --base "
        ));
        assert!(!run.contains("cargo build") && !run.contains("cargo test"));
    }
}

/// hgl-compiler#2694: the list checks run first on every pull request, and
/// those of the pins' lists when a pin under `spec/` moves.
#[test]
fn hgl_compiler_checks_lists_early_and_a_moved_pins_cases() {
    use hgl_ai_proto::build::Platform;

    let recipe = Recipe::parse(include_str!("../../../recipes/hgl-compiler.toml")).unwrap();
    for (path, pins) in [
        ("spec/hgl_core", true),
        ("crates/hgl_cli/src/main.rs", false),
    ] {
        let steps = selected(&recipe, Platform::Linux, &[path]);
        assert!(steps.contains(&"check-lists".to_string()), "{path}");
        assert_eq!(
            steps.contains(&"check-lists-pins".to_string()),
            pins,
            "{path}"
        );
    }
    for platform in [Platform::Linux, Platform::Macos, Platform::Windows] {
        let list = step_of(&recipe, "check-lists");
        assert!(list.on.is_none(), "{platform}");
        assert!(
            list.run_for(platform)
                .unwrap()
                .contains("check-lists --no-pins")
        );
        for name in ["test", "test-full"] {
            let test = step_of(&recipe, name);
            assert!(test.needs.contains(&"step:check-lists".into()));
            assert!(
                test.run_for(platform)
                    .unwrap()
                    .contains("HGL_AI_RETRY_CARGO_TARGETS")
            );
        }
    }
    for (name, flag) in [("check-lists", "--no-pins"), ("check-lists-pins", "--pins")] {
        let run = step_of(&recipe, name).run_for(Platform::Linux).unwrap();
        // A checkout from before the command passes.
        assert!(run.contains("[ ! -f crates/hgl_build_tool/src/list_checks.rs ]"));
        assert!(run.contains(&format!("check-lists {flag} -- --message-format=json")));
    }
}

/// Windows PowerShell 5.1 can lose embedded quotes when passing a script
/// to cmd.exe. Give the output path directly to PowerShell as one argument.
#[test]
fn windows_layer_table_path_stays_out_of_the_native_command_line() {
    use hgl_ai_proto::build::Platform;
    let recipe = Recipe::parse(include_str!("../../../recipes/hgl-compiler.toml")).unwrap();
    let run = step_of(&recipe, "check-analyser-layers")
        .run_for(Platform::Windows)
        .unwrap();
    assert!(!run.contains("cmd /"));
    assert!(run.contains("-RedirectStandardOutput $table"));
    assert!(run.contains("check-analyser-layers --base $table"));
    assert!(run.contains("exit $show.ExitCode"));
}

/// A multi-commit fast-forward must compare against the pre-merge table,
/// even when the last commit leaves the raised counts unchanged.
#[cfg(feature = "integration-tests")]
#[test]
fn hgl_compiler_layer_check_passes_the_gate_base_and_propagates_failure() {
    use hgl_ai_proto::build::Platform;
    use std::{fs, process::Command};

    let recipe = Recipe::parse(include_str!("../../../recipes/hgl-compiler.toml")).unwrap();
    let run = step_of(&recipe, "check-analyser-layers")
        .run_for(Platform::Linux)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| assert_eq!(git_in(dir.path(), args).0, 0);
    let table = dir.path().join("crates/hgl_analyser/layers.toml");
    git(&["init", "-q"]);
    fs::create_dir_all(table.parent().unwrap()).unwrap();
    fs::write(&table, "uses = 1\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "change"]);
    fs::write(&table, "uses = 2\n").unwrap();
    git(&["commit", "-qam", "raise"]);
    git(&["commit", "--allow-empty", "-qm", "follow-up"]);
    git(&["switch", "-q", "-"]);
    git(&["merge", "--ff-only", "change"]);

    // expected: Some(table) runs the check; None skips (no base); Some("!") fails.
    let check = |base: Option<&str>, cold: bool, expected: Option<&str>| {
        let mut sh = Command::new("sh");
        sh.current_dir(dir.path())
            .env("HGL_AI_BUILD_DIR", dir.path())
            .env("HGL_AI_BUILD_COLD", if cold { "1" } else { "0" })
            .env_remove("HGL_AI_BASE_SHA");
        if let Some(base) = base {
            sh.env("HGL_AI_BASE_SHA", base);
        }
        let script = format!(
            r#"cargo() {{ cat "$9" && return 17; }}
{run}"#
        );
        let result = sh.args(["-c", &script]).output().unwrap();
        if expected == Some("!") {
            assert!(
                !result.status.success() && result.stdout.is_empty(),
                "{result:?}"
            );
        } else if let Some(table) = expected {
            assert_eq!(result.status.code(), Some(17), "{result:?}");
            assert_eq!(result.stdout, table.as_bytes());
        } else {
            // A builder that passes no base predates HGL_AI_BASE_SHA: the step
            // skips there instead of failing every gate (hgl-ai#2626).
            assert!(
                result.status.success()
                    && result.stdout.is_empty()
                    && String::from_utf8_lossy(&result.stderr).contains("skipped"),
                "{result:?}"
            );
        }
    };
    // Pre-upgrade builders can use the merge in a fresh checkout only.
    check(None, true, Some("uses = 1\n"));
    let base = String::from_utf8(git_in(dir.path(), &["rev-parse", "HEAD~2"]).1).unwrap();
    check(Some(base.trim()), false, Some("uses = 1\n"));
    let head = String::from_utf8(git_in(dir.path(), &["rev-parse", "HEAD"]).1).unwrap();
    // An up-to-date checkout has the head as its base. Ignore stale ORIG_HEAD.
    check(Some(head.trim()), false, Some("uses = 2\n"));
    check(None, false, None);
    // An explicit `none` base still fails, warm or cold.
    check(Some("none"), false, Some("!"));
    check(Some("none"), true, Some("!"));
    git(&["update-ref", "-d", "ORIG_HEAD"]);
    check(Some(head.trim()), true, Some("uses = 2\n"));
    // A cold checkout with no ORIG_HEAD to fall back on still fails.
    check(None, true, Some("!"));
}

/// hgl-ai#1104: the macOS C++ suite of hgl-compiler's release (`cpp-macos`), one
/// recipe step per step of the job, split like the Linux `cpp` section so that
/// each step keeps one parser. Linux and Windows keep ci.yml's steps.
#[test]
fn hgl_compiler_macos_steps_run_the_cpp_macos_suite() {
    use hgl_ai_build::recipe::{Need, ParserKind};
    use hgl_ai_proto::build::Platform;
    let p =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl-compiler.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    assert_eq!(r.repo, "hgl-compiler");

    // The Linux plan is the ci.yml jobs, unchanged by the macOS suite.
    let linux = r.plan(Platform::Linux, None).unwrap();
    assert_eq!(
        linux.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        [
            "fmt",
            "check-lists",
            "check-lists-pins",
            "clippy",
            "check-analyser-layers",
            "test",
            "test-full",
            "runtime-plain",
            "runtime-plain-test",
            "runtime-sanitize",
            "runtime-sanitize-test",
            "sdk-plain",
            "sdk-full",
            "sdk-sanitize",
            "sdk-sanitize-full",
            "build-tool-test",
            "core-cases",
            "core-doc-examples"
        ]
    );
    // The compiler's own crates run at opt-level 1; the dependencies as in ci.yml.
    let test = linux.iter().find(|s| s.name == "test").unwrap();
    let test = test.run_for(Platform::Linux).unwrap();
    assert!(test.contains("--config profile.dev.opt-level=1 "), "{test}");
    assert_eq!(test.matches("opt-level").count(), 1, "{test}");

    let mac = r.plan(Platform::Macos, None).unwrap();
    assert_eq!(
        mac.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        [
            "fmt",
            "check-lists",
            "clippy",
            "check-analyser-layers",
            "test",
            "test-full",
            "macos-runtime-plain",
            "macos-runtime-plain-test",
            "macos-runtime-sanitize",
            "macos-runtime-sanitize-test",
            "macos-sdk-plain",
            "macos-sdk-full",
            "macos-core-cases",
            "macos-sdk-sanitize",
            "macos-sdk-sanitize-full",
            "macos-core-cases-sanitize"
        ]
    );

    // cpp-macos runs the workspace tests with dependencies at opt-level=3.
    let test = mac.iter().find(|s| s.name == "test").unwrap();
    let run = test.run_for(Platform::Macos).unwrap();
    assert!(
        run.contains(r#"--config "profile.dev.package.'*'.opt-level=3""#),
        "{run}"
    );

    // Every C++ step is macOS-only. The steps that build against the SDK
    // need it from the builder's prefix and name Apple clang at deployment
    // target 26.0; the two ctest steps only rerun the tree their build made.
    let plain_flags = "";
    let sanitize_flags =
        "-fsanitize=address,undefined -fno-omit-frame-pointer -fno-sanitize-recover=undefined";
    let sdk_steps = [
        "macos-runtime-plain",
        "macos-runtime-sanitize",
        "macos-sdk-plain",
        "macos-sdk-full",
        "macos-core-cases",
        "macos-sdk-sanitize",
        "macos-sdk-sanitize-full",
        "macos-core-cases-sanitize",
    ];
    for s in &mac[6..] {
        assert_eq!(
            s.platforms.as_deref(),
            Some(&[Platform::Macos][..]),
            "{}",
            s.name
        );
        if sdk_steps.contains(&s.name.as_str()) {
            let needs = s.needs();
            assert!(
                needs.contains(&Need::Sdk("hgraph-sdks".into())),
                "{} needs sdk:hgraph-sdks",
                s.name
            );
            assert!(
                needs.contains(&Need::Sdk("hgraph-deps".into())),
                "{} needs sdk:hgraph-deps",
                s.name
            );
            for (k, v) in [
                ("CC", "clang"),
                ("CXX", "clang++"),
                ("MACOSX_DEPLOYMENT_TARGET", "26.0"),
            ] {
                assert_eq!(s.env.get(k), Some(&v.to_string()), "{} env {k}", s.name);
            }
        } else {
            assert!(
                matches!(
                    s.name.as_str(),
                    "macos-runtime-plain-test" | "macos-runtime-sanitize-test"
                ),
                "{}",
                s.name
            );
            assert!(
                !s.needs().iter().any(|n| matches!(n, Need::Sdk(_))),
                "{} runs the built tree, not the SDKs",
                s.name
            );
        }
    }

    // The plain runtime build and its sanitized twin; the tests are ctest
    // steps on the tree the build step made, with doctest staged (a macOS
    // builder step has no network to download it).
    let plain = mac
        .iter()
        .find(|s| s.name == "macos-runtime-plain")
        .unwrap();
    let sanitize = mac
        .iter()
        .find(|s| s.name == "macos-runtime-sanitize")
        .unwrap();
    for (s, dir, flags) in [
        (plain, "cpp-macos-plain", None),
        (sanitize, "cpp-macos-sanitize", Some("-DHGLRT_SANITIZE=ON")),
    ] {
        let run = s.run_for(Platform::Macos).unwrap();
        assert!(
            run.contains(&format!("build=\"$HGL_AI_BUILD_DIR/{dir}\"")),
            "{run}"
        );
        assert!(run.contains("-DCMAKE_BUILD_TYPE=Debug"), "{run}");
        assert!(
            run.contains(
                r#"-DFETCHCONTENT_SOURCE_DIR_DOCTEST="$HGL_AI_SOURCE_DOCTEST/doctest-2.5.3""#
            ),
            "{run}"
        );
        assert_eq!(
            run.contains("-DHGLRT_SANITIZE=ON"),
            flags.is_some(),
            "{run}"
        );
        assert_eq!(s.parser, ParserKind::Clang);
        assert_eq!(s.address_limit, flags.map(|_| false));
    }
    for name in ["macos-runtime-plain-test", "macos-runtime-sanitize-test"] {
        let s = mac.iter().find(|s| s.name == name).unwrap();
        let run = s.run_for(Platform::Macos).unwrap();
        assert!(
            run.contains("ctest --test-dir \"$HGL_AI_BUILD_DIR/"),
            "{run}"
        );
        assert!(run.contains(r#"--parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-1}""#));
        assert_eq!(s.parser, ParserKind::Ctest);
        assert!(
            s.needs()
                .iter()
                .any(|n| matches!(n, Need::Step(st) if st.starts_with("macos-runtime-"))),
            "{name} needs its build step"
        );
        // Only the sanitized tree's ctest runs ASan binaries.
        assert_eq!(s.address_limit, name.contains("sanitize").then_some(false));
    }
    let doctest = r
        .sources
        .iter()
        .find(|s| s.name == "doctest")
        .expect("doctest is a staged source");
    assert!(doctest.url.contains("/refs/tags/v2.5.3"), "{}", doctest.url);
    assert!(plain.needs().contains(&Need::Source("doctest".into())));

    // Only the sanitized PR sample must bypass the script's full selection.
    let sdk_plain = step_of(&r, "macos-sdk-plain");
    let sdk_san = step_of(&r, "macos-sdk-sanitize");
    let sdk_full = step_of(&r, "macos-sdk-full");
    let sdk_san_full = step_of(&r, "macos-sdk-sanitize-full");
    for (s, sanitized) in [
        (sdk_plain, false),
        (sdk_full, false),
        (sdk_san, true),
        (sdk_san_full, true),
    ] {
        let run = s.run_for(Platform::Macos).unwrap();
        assert!(
            run.contains("jobs=${CMAKE_BUILD_PARALLEL_LEVEL:-1}"),
            "{run}"
        );
        assert!(run.contains("cases=$jobs"), "{run}");
        if s.name != sdk_san.name {
            assert!(run.contains("scripts/check-hgraph-sdk.sh"), "{run}");
            assert!(run.contains(r#""$script" "$jobs" "$cases""#), "{run}");
        }
        assert!(
            run.contains(r#"--config "profile.dev.package.'*'.opt-level=3""#),
            "{run}"
        );
        let flags = if sanitized {
            sanitize_flags
        } else {
            plain_flags
        };
        assert_eq!(
            s.env.get("HGL_CPP_FLAGS"),
            Some(&flags.to_string()),
            "{}",
            s.name
        );
        assert_eq!(s.parser, ParserKind::Cargo);
        assert_eq!(s.address_limit, sanitized.then_some(false));
        if sanitized {
            assert_eq!(
                s.env.get("HGL_NATIVE_CACHE"),
                Some(&"$HGL_AI_BUILD_DIR/native-sanitize".to_string())
            );
        }
    }
    let cases = mac.iter().find(|s| s.name == "macos-core-cases").unwrap();
    let cases_san = mac
        .iter()
        .find(|s| s.name == "macos-core-cases-sanitize")
        .unwrap();
    let cases_run = cases.run_for(Platform::Macos).unwrap();
    assert!(
        cases_run.contains(
            r#"cargo build --locked --config "profile.dev.package.'*'.opt-level=3" --bin hgl"#
        ),
        "{cases_run}"
    );
    assert!(
        cases_run.contains(r#"check-core "${CARGO_TARGET_DIR:-target}/debug/hgl" spec/hgl_core"#),
        "{cases_run}"
    );
    assert_eq!(cases.env.get("HGL_CPP_FLAGS"), Some(&"".to_string()));
    assert_eq!(cases_san.run_for(Platform::Macos).unwrap(), cases_run);
    assert_eq!(
        cases_san.env.get("HGL_CPP_FLAGS"),
        Some(&sanitize_flags.to_string())
    );
    assert_eq!(
        cases_san.env.get("HGL_NATIVE_CACHE"),
        Some(&"$HGL_AI_BUILD_DIR/native-core-sanitize".to_string())
    );
    assert_eq!(cases_san.address_limit, Some(false));
    assert_eq!(cases_san.parser, ParserKind::Lines);
}

/// hgl-ai#692 review: an unbounded `uv pip install` aborted under an address-space
/// cap on a many-CPU host. The bound must be exported before the first install.
#[test]
fn hgraph_deps_bounds_uv_installs_before_installing() {
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let deps = r.steps.iter().find(|s| s.name == "deps").unwrap();
    let run = deps.run_for(Platform::Linux).unwrap();
    let bound = run
        .find("export UV_CONCURRENT_INSTALLS=")
        .expect("bound exported");
    let install = run.find("uv\" pip install").expect("an install");
    assert!(bound < install, "the bound follows the first install");
}

/// hgl-ai#862: unbounded tokio/rayon worker threads on a many-CPU host can abort
/// inside `DeltaTable.__init__` under the Linux `wheel-test` memory cap.
#[test]
fn hgraph_wheel_test_bounds_worker_threads() {
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let step = step_of(&r, "wheel-test");
    assert_eq!(step.platforms.as_deref(), Some(&[Platform::Linux][..]));
    assert_eq!(step.memcap_bytes(), 16u64 << 30);
    for key in ["TOKIO_WORKER_THREADS", "RAYON_NUM_THREADS"] {
        let val = step
            .env
            .get(key)
            .unwrap_or_else(|| panic!("wheel-test missing {key}"));
        let n: usize = val
            .parse()
            .unwrap_or_else(|e| panic!("wheel-test {key}={val:?}: {e}"));
        assert!(
            (1..=8).contains(&n),
            "wheel-test {key}={n} must be bounded in 1..=8"
        );
    }
}

/// hgl-ai#1101: macOS builds the release's core wheel (release-platform-wheel.yml,
/// macos-26) offline. fmt, spdlog and simdjson, which a wheel build always fetches,
/// and date come from staged sources at the directory each archive unpacks to; the
/// Python tools come from an SDK venv. The wheel is checked as the release checks it.
#[test]
fn hgraph_macos_wheel_mirrors_the_release() {
    use hgl_ai_build::recipe::{Need, source_var};
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let plan = r.plan(Platform::Macos, None).unwrap();
    let names: Vec<_> = plan.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(&names[..2], ["wheel-macos", "wheel-test-macos"]);
    let wheel = r.steps.iter().find(|s| s.name == "wheel-macos").unwrap();
    let run = wheel.run_for(Platform::Macos).unwrap();
    for flag in [
        "MACOSX_DEPLOYMENT_TARGET=26.0",
        "-DCMAKE_OSX_DEPLOYMENT_TARGET=26.0",
        "-DHGRAPH_WARNINGS_AS_ERRORS=ON",
        "-DHGRAPH_ENABLE_COMPILER_CACHE=OFF",
        "-DFETCHCONTENT_FULLY_DISCONNECTED=ON",
        "-DCMAKE_DISABLE_FIND_PACKAGE_date=ON",
        "CC=/usr/bin/clang CXX=/usr/bin/clang++",
        "CMAKE_GENERATOR=Ninja",
        "-m build --wheel --no-isolation --skip-dependency-check",
        "tools/audit_distribution.py",
        "-cp312-abi3-",
        "-macosx_26_0_arm64.whl",
        "abi3audit\" --strict",
    ] {
        assert!(run.contains(flag), "{flag}: {run}");
    }
    for (name, cmake, top) in [
        ("date", "DATE", "date-"),
        ("fmt", "FMT", "fmt-"),
        ("spdlog", "SPDLOG", "spdlog-"),
        ("simdjson", "SIMDJSON", "simdjson-"),
    ] {
        let src = r.sources.iter().find(|s| s.name == name).unwrap();
        let tag = src.url.rsplit_once('/').unwrap().1;
        let tag = tag.trim_start_matches('v').trim_end_matches(".tar.gz");
        let want = format!(
            "-DFETCHCONTENT_SOURCE_DIR_{cmake}=${}/{top}{tag}",
            source_var(name)
        );
        assert!(run.contains(&want), "{want}: {run}");
        assert!(wheel.needs().contains(&Need::Source(name.into())));
    }
    assert!(wheel.needs().contains(&Need::Sdk("hgraph-python".into())));
    let test = r
        .steps
        .iter()
        .find(|s| s.name == "wheel-test-macos")
        .unwrap();
    let run = test.run_for(Platform::Macos).unwrap();
    assert!(
        run.contains("-m pytest python/tests -q -m \"not wip\""),
        "{run}"
    );
    assert!(test.needs().contains(&Need::Step("wheel-macos".into())));
    for s in [wheel, test] {
        for p in [Platform::Linux, Platform::Windows] {
            assert!(!s.applies(p), "{}: {p}", s.name);
        }
    }
}

/// hgl-ai#1101: Windows builds the same wheel through the developer environment, which
/// the step adopts from msvc-cmake.cmd because the wheel build runs cmake itself. The
/// release's Windows flags are kept; the suite installs the wheel as the Linux one does.
#[test]
fn hgraph_windows_wheel_mirrors_the_release() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let wheel = step_of(&r, "wheel-msvc");
    let run = full_run(&r, "wheel-msvc", Platform::Windows);
    for flag in [
        "msvc-cmake.cmd -E environment",
        "CMAKE_GENERATOR = \"Ninja\"",
        "-DHGRAPH_WARNINGS_AS_ERRORS=OFF",
        "-DCMAKE_POLICY_DEFAULT_CMP0141=NEW",
        "-DCMAKE_MSVC_DEBUG_INFORMATION_FORMAT=$<$<CONFIG:Debug,RelWithDebInfo>:Embedded>",
        "uv venv --python 3.12",
        "pyarrow==26.0.0",
        "-m build --wheel --no-isolation --skip-dependency-check",
        "-cp312-abi3-",
        "-win_amd64.whl",
        "tools/audit_distribution.py",
        "abi3audit.exe\" --strict",
    ] {
        assert!(run.contains(flag), "{flag}: {run}");
    }
    assert!(wheel.needs().contains(&Need::Tool("msvc-cmake".into())));
    // uv's directory goes first on PATH, in the helper every other step sources, and no
    // step needs `tool:uv`, which the non-interactive ssh PATH would fail.
    let helpers = step_of(&r, "msvc-helpers")
        .run_for(Platform::Windows)
        .unwrap();
    let path = helpers
        .find("$env:PATH = \"$env:USERPROFILE\\.local\\bin;$env:PATH\"")
        .expect("uv's directory goes first on PATH");
    assert!(path < helpers.find("Get-Command uv").unwrap());
    let test = step_of(&r, "wheel-test-msvc");
    for s in &r.steps {
        if s.applies(Platform::Windows) {
            assert!(!s.needs().contains(&Need::Tool("uv".into())), "{}", s.name);
            let run = s.run_for(Platform::Windows).unwrap();
            if s.name != "msvc-helpers" && s.name != "msvc-checks" {
                assert!(
                    run.contains(". \"$env:HGL_AI_BUILD_DIR/hgraph-msvc.ps1\""),
                    "{}: sources the helper",
                    s.name
                );
            }
        }
    }
    let run = test.run_for(Platform::Windows).unwrap();
    assert!(
        run.contains("uv sync --frozen --all-extras --all-groups"),
        "{run}"
    );
    assert!(
        run.contains("-m pytest python/tests -q -m \"not wip\""),
        "{run}"
    );
    assert!(test.needs().contains(&Need::Step("wheel-msvc".into())));
    for s in [wheel, test] {
        for p in [Platform::Linux, Platform::Macos] {
            assert!(!s.applies(p), "{}: {p}", s.name);
        }
    }
}

const PACKAGES: [&str; 4] = ["kafka", "analytics", "web", "persistence"];

fn step_of<'a>(r: &'a Recipe, name: &str) -> &'a hgl_ai_build::Step {
    r.steps
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no step {name}"))
}

/// A step's script with, on Windows, the helper functions it dot-sources.
fn full_run(r: &Recipe, name: &str, p: hgl_ai_proto::build::Platform) -> String {
    let mut text = step_of(r, name).run_for(p).unwrap().to_string();
    if p == hgl_ai_proto::build::Platform::Windows {
        for h in ["msvc-helpers", "msvc-checks"] {
            text.push_str(step_of(r, h).run_for(p).unwrap());
        }
    }
    text
}

/// hgl-ai#1101: the owner's choice "build the extensions but only test on one platform
/// for now". All three platforms build and audit the four extension wheels, one step
/// each after one environment step; only Linux runs their suites (Kafka's integration
/// tier with them); no source distributions are built. The macOS build is offline: every
/// fetched dependency is a staged source at the directory its archive unpacks to.
#[test]
fn hgraph_extensions_are_built_everywhere_and_tested_on_linux() {
    use hgl_ai_build::recipe::{Need, source_var};
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    assert!(
        r.steps.iter().all(|s| !s.name.contains("sdist")),
        "no sdists"
    );
    for (suffix, p, core, tag, env) in [
        ("", Platform::Linux, "wheel", "linux_x86_64", "ext-env"),
        (
            "-macos",
            Platform::Macos,
            "wheel-macos",
            "macosx_26_0_arm64",
            "ext-env-macos",
        ),
        (
            "-msvc",
            Platform::Windows,
            "wheel-msvc",
            "win_amd64",
            "ext-env-msvc",
        ),
    ] {
        let env_step = step_of(&r, env);
        assert!(env_step.needs().contains(&Need::Step(core.into())), "{env}");
        for pkg in PACKAGES {
            let name = format!("ext-{pkg}{suffix}");
            let s = step_of(&r, &name);
            let run = full_run(&r, &name, p);
            for want in ["abi3audit", "audit_distribution.py", "--no-isolation", tag] {
                assert!(run.contains(want), "{name}: {want}");
            }
            assert!(!run.contains("pytest"), "{name}: builds, does not test");
            assert!(
                !run.contains("build_extension_wheel.py"),
                "{name}: that tool always tests"
            );
            assert!(s.needs().contains(&Need::Step(env.into())), "{name}");
            for other in [Platform::Linux, Platform::Macos, Platform::Windows] {
                assert_eq!(s.applies(other), other == p, "{name}: {other}");
            }
            let own = format!("extensions/{pkg}/**");
            let paths = s.paths.as_ref().unwrap_or_else(|| panic!("{name}: paths"));
            assert!(paths.contains(&own), "{name}: {paths:?}");
            assert!(paths.contains(&"src/**".to_string()), "{name}: the core");
        }
    }
    // The Fabric extension is removed (hgl-ai#1754): no step builds, tests or watches it.
    for s in &r.steps {
        let step = format!("{s:?}").to_lowercase();
        assert!(!step.contains("fabric"), "{}: {step}", s.name);
    }
    // Linux web links the release's pinned private static OpenSSL, not the host's.
    let run = step_of(&r, "ext-web").run_for(Platform::Linux).unwrap();
    assert!(run.contains("openssl-3.5.9.tar.gz"), "{run}");
    assert!(
        run.contains("603f5602e2eef00d77fbd429d34dcd5822bb301757a1bc9cdb24c670f1eb859a"),
        "{run}"
    );
    // Tests: Linux only, one step per package.
    for pkg in PACKAGES {
        let name = format!("ext-test-{pkg}");
        let test = step_of(&r, &name);
        let run = test.run_for(Platform::Linux).unwrap();
        let suite = format!(
            "python -m pytest extensions/{pkg}/python/tests -q -m \"not wip and not integration\""
        );
        assert!(run.contains(&suite), "{name}: {run}");
        assert!(test.needs().contains(&Need::Step(format!("ext-{pkg}"))));
        assert!(!test.applies(Platform::Macos) && !test.applies(Platform::Windows));
        assert_eq!(
            run.contains("extensions/kafka/python/tests -q -m integration"),
            pkg == "kafka",
            "{name}: Kafka's integration tier"
        );
    }
    // macOS: offline, so each fetched dependency is a staged source its package needs.
    for (pkg, name, cmake, dir) in [
        ("kafka", "librdkafka", "LIBRDKAFKA", "librdkafka-2.15.0"),
        (
            "persistence",
            "curl",
            "HGRAPH_PERSISTENCE_CURL",
            "curl-curl-8_11_1",
        ),
        ("web", "curl", "CURL", "curl-curl-8_11_1"),
        ("web", "nghttp2", "NGHTTP2", "nghttp2-1.64.0"),
        ("web", "boost", "BOOST", "boost-1.87.0"),
        ("analytics", "boost-math", "BOOST_MATH", "math-boost-1.91.0"),
    ] {
        let s = step_of(&r, &format!("ext-{pkg}-macos"));
        let run = s.run_for(Platform::Macos).unwrap();
        let want = format!(
            "-DFETCHCONTENT_SOURCE_DIR_{cmake}=${}/{dir}",
            source_var(name)
        );
        assert!(run.contains(&want), "{pkg}: {want}");
        assert!(
            s.needs().contains(&Need::Source(name.into())),
            "{pkg}: {name}"
        );
        assert!(
            run.contains("-DFETCHCONTENT_FULLY_DISCONNECTED=ON"),
            "{pkg}"
        );
    }
    assert!(
        step_of(&r, "ext-web-macos")
            .run_for(Platform::Macos)
            .unwrap()
            .contains("-DHGRAPH_WEB_FORCE_FETCH_DEPENDENCIES=ON")
    );
    assert!(
        step_of(&r, "ext-analytics-macos")
            .run_for(Platform::Macos)
            .unwrap()
            .contains("-DCMAKE_DISABLE_FIND_PACKAGE_boost_math=ON")
    );
    // Windows: the developer environment, and uv's directory first on PATH.
    for pkg in PACKAGES {
        let win = step_of(&r, &format!("ext-{pkg}-msvc"))
            .run_for(Platform::Windows)
            .unwrap();
        assert!(win.contains("\nAdopt\n"), "{win}");
        assert!(
            win.trim_end().ends_with(&format!("BuildExt {pkg}")),
            "{win}"
        );
    }
}

/// hgl-ai#1101: the release's Python 3.12 test job also builds the installed Python
/// extension consumer and the installed native consumer; so do the core wheel's test
/// steps on every platform.
#[test]
fn hgraph_core_wheel_tests_run_the_installed_consumers() {
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    for (name, p) in [
        ("wheel-test", Platform::Linux),
        ("wheel-test-macos", Platform::Macos),
        ("wheel-test-msvc", Platform::Windows),
    ] {
        let run = step_of(&r, name).run_for(p).unwrap();
        for consumer in [
            "tests/python_extension_consumer/check.py",
            "tests/install_consumer/check.py",
        ] {
            assert!(run.contains(consumer), "{name}: {consumer}");
        }
    }
}

/// Run git in `dir`: its exit status (0 or 1) and standard output.
#[cfg(feature = "integration-tests")]
fn git_in(dir: &std::path::Path, args: &[&str]) -> (i32, Vec<u8>) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.code().is_some_and(|c| c <= 1), "git {args:?}");
    (out.status.code().unwrap(), out.stdout)
}

/// hgl-ai#1742: against a real tree, the files nothing names are listed by
/// `unnamed_files_args`, and a change to one is found by the pathspecs the planner
/// uses; a file a step's `paths` or an `inert` pattern names is in neither.
#[test]
#[cfg(feature = "integration-tests")]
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
        let specs = hgl_ai_build::recipe::unnamed_pathspecs(&r.every_named_pattern());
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
    let specs = hgl_ai_build::recipe::unnamed_pathspecs(&plain.every_named_pattern());
    let mut args = vec!["diff", "--quiet", "--no-renames", "HEAD~1", "HEAD", "--"];
    args.extend(specs.iter().map(String::as_str));
    assert_eq!(git(&args).0, 1);
}

/// The steps a pull request selects, as the builder's changed-path selection decides
/// it: a step without `paths` always runs, one with `paths` runs when `git diff` between
/// the base and the head touches them, or when a selected later step needs it.
fn selected(r: &Recipe, p: hgl_ai_proto::build::Platform, changed: &[&str]) -> Vec<String> {
    use hgl_ai_build::recipe::Need;
    #[cfg(feature = "integration-tests")]
    let dir = tempfile::tempdir().unwrap();
    #[cfg(feature = "integration-tests")]
    let git = {
        let git = |args: &[&str]| git_in(dir.path(), args).0;
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("README.md"), "base").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        for c in changed {
            let f = dir.path().join(c);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "change").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "head"]);
        git
    };
    let touched = |args: &[&str]| {
        let specs = &args[args.iter().position(|s| *s == "--").unwrap() + 1..];
        let scripted = changed.iter().any(|p| pathspec::pathspecs_match(specs, p));
        #[cfg(feature = "integration-tests")]
        assert_eq!(scripted, git(args) == 1, "{args:?} for {changed:?}");
        scripted
    };
    // hgl-ai#1742: with an `inert` list, a change nothing names runs every step.
    let unnamed = r.named_patterns().is_some() && {
        let specs = hgl_ai_build::recipe::unnamed_pathspecs(&r.every_named_pattern());
        let mut args = vec!["diff", "--quiet", "--no-renames", "HEAD~1", "HEAD", "--"];
        args.extend(specs.iter().map(String::as_str));
        touched(&args)
    };
    let mut needed = std::collections::BTreeSet::new();
    let mut picked = Vec::new();
    for s in r.plan(p, None).unwrap().into_iter().rev() {
        let on = match &s.paths {
            None => true,
            Some(_) if unnamed => true,
            Some(paths) => {
                let specs: Vec<_> = paths.iter().map(|x| format!(":(top,glob){x}")).collect();
                let mut args = vec!["diff", "--quiet", "--no-renames", "HEAD~1", "HEAD", "--"];
                args.extend(specs.iter().map(String::as_str));
                touched(&args) || needed.contains(&s.name)
            }
        };
        if on {
            needed.extend(s.needs().into_iter().filter_map(|n| match n {
                Need::Step(d) => Some(d),
                _ => None,
            }));
            picked.push(s.name.clone());
        }
    }
    picked.reverse();
    picked
}

/// hgl-ai#1101: build only what a change affects. A change confined to one extension
/// selects its steps and what they need (the environment step) and no other
/// extension's; a core change, or one to a shared tool, selects every extension; a
/// change to docs selects none.
#[test]
fn hgraph_extension_steps_follow_the_changed_paths() {
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let ext = |p: Platform, changed: &[&str]| -> Vec<String> {
        selected(&r, p, changed)
            .into_iter()
            .filter(|n| n.starts_with("ext-"))
            .collect()
    };
    for (suffix, p, env) in [
        ("", Platform::Linux, "ext-env"),
        ("-macos", Platform::Macos, "ext-env-macos"),
        ("-msvc", Platform::Windows, "ext-env-msvc"),
    ] {
        let mut kafka = vec![env.to_string(), format!("ext-kafka{suffix}")];
        if p == Platform::Linux {
            kafka.push("ext-test-kafka".into());
        }
        assert_eq!(ext(p, &["extensions/kafka/src/producer.cpp"]), kafka, "{p}");
        let mut web = vec![env.to_string(), format!("ext-web{suffix}")];
        if p == Platform::Linux {
            web.push("ext-test-web".into());
        }
        assert_eq!(
            ext(p, &["extensions/web/python/hgraph_web/x.py"]),
            web,
            "{p}"
        );
        let mut persistence = vec![env.to_string(), format!("ext-persistence{suffix}")];
        if p == Platform::Linux {
            persistence.push("ext-test-persistence".into());
        }
        assert_eq!(
            ext(p, &["extensions/persistence/src/a.cpp"]),
            persistence,
            "{p}"
        );
        // The core, and the shared tools and build files, select every extension.
        for core in [
            "src/runtime.cpp",
            "include/hgraph/a.h",
            "python/hgraph/a.py",
            "tools/audit_distribution.py",
            "CMakeLists.txt",
            "pyproject.toml",
        ] {
            let all = ext(p, &[core]);
            for pkg in PACKAGES {
                assert!(
                    all.iter().any(|n| n == &format!("ext-{pkg}{suffix}")),
                    "{p}: {core} selects {pkg}"
                );
            }
        }
        assert!(ext(p, &["docs/guide.md"]).is_empty(), "{p}: docs");
    }
    // The core wheel itself is always built: the extensions need it.
    assert!(
        selected(&r, Platform::Linux, &["extensions/kafka/src/a.cpp"])
            .contains(&"wheel".to_string())
    );
}

/// hgl-ai#1101: a step to a Windows remote is one encoded PowerShell command of at most
/// 8000 bytes, the step wrapper's environment lines included; wheel-msvc was refused at
/// 8950. The wrapper below carries 500 characters more environment than the failed run's
/// measured one, so a step that passes here has that margin.
#[test]
fn hgraph_windows_steps_fit_the_remote_command_limit() {
    use hgl_ai_build::exec::ssh::{Dialect, MAX_COMMAND};
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let dir = "C:/hgl-ai/work/jobs/20261205-063201-1cb832";
    let env: Vec<(String, String)> = [
        ("HGL_AI_BUILD_ID", "20261205-063201-1cb832".to_string()),
        ("HGL_AI_SRC", format!("{dir}/src")),
        ("HGL_AI_BUILD_DIR", format!("{dir}/build")),
        ("CARGO_TARGET_DIR", format!("{dir}/build/cargo-target")),
        ("TMPDIR", format!("{dir}/tmp")),
        ("HGL_AI_MARGIN", "x".repeat(500)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let plan = r.plan(Platform::Windows, None).unwrap();
    assert!(plan.len() >= 9, "{} Windows steps", plan.len());
    for s in plan {
        let script = Dialect::PowerShell.step(
            &format!("{dir}/src"),
            &env,
            s.run_for(Platform::Windows).unwrap(),
        );
        let command = Dialect::PowerShell.command(&script);
        assert!(
            command.is_ok(),
            "{}: {command:?} (limit {MAX_COMMAND})",
            s.name
        );
    }
}

/// Each hgl-compiler C++ step takes the hgraph SDK of the checkout's own
/// `HGRAPH_TAG` from the builder's `hgraph-sdks` directory, so one builder
/// serves main and a pull request that moves the tag at once: no step names a
/// single SDK prefix, and each stops, naming the tag, where none is installed.
#[test]
fn hgl_compiler_cpp_steps_choose_the_sdk_of_hgraph_tag() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let p =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl-compiler.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    let choose = r#"export HGL_HGRAPH_SDK="$HGL_SDK_HGRAPH_SDKS/hgraph-sdk-${HGL_AI_HGRAPH_TAG:-$(cat HGRAPH_TAG)}"; [ -f "$HGL_HGRAPH_SDK/hgl-sdk.txt" ] || { echo "missing SDK manifest $HGL_HGRAPH_SDK/hgl-sdk.txt" >&2; exit 1; }"#;
    let mut seen = 0;
    for platform in [Platform::Linux, Platform::Macos] {
        for s in r.plan(platform, None).unwrap() {
            let needs = s.needs();
            assert!(
                !needs.contains(&Need::Sdk("hgraph".into())),
                "{} names one SDK prefix (sdk:hgraph)",
                s.name
            );
            assert!(
                !s.env.contains_key("HGL_HGRAPH_SDK"),
                "{} sets HGL_HGRAPH_SDK in env; its run chooses it by HGRAPH_TAG",
                s.name
            );
            if needs.contains(&Need::Sdk("hgraph-sdks".into())) {
                seen += 1;
                let run = s.run_for(platform).unwrap();
                assert!(
                    run.trim_start_matches("set -e\n").starts_with(choose),
                    "{} does not first choose the SDK of HGRAPH_TAG: {run}",
                    s.name
                );
            }
        }
    }
    assert_eq!(seen, 16, "the eight Linux and eight macOS SDK steps");
}

/// hgl-ai#1213: hgl_core runs the rule-head check, body check, both
/// --rejections-only suites, and both C++ suites on Linux with a pinned
/// hgl-compiler checkout, also built on macOS, and uses path filters so
/// doc-only changes run only what they need.
#[test]
fn hgl_core_recipe_pins_compiler_and_filters_doc_changes() {
    use hgl_ai_build::recipe::{Need, ParserKind};
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl_core.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    assert_eq!(r.repo, "hgl_core");
    assert_eq!(
        r.plan(Platform::Macos, None)
            .unwrap()
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["script-tests", "compiler", "core-body-tests"]
    );
    assert!(r.plan(Platform::Windows, None).unwrap().is_empty());

    let linux = r.plan(Platform::Linux, None).unwrap();
    assert_eq!(
        linux.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        [
            "rule-heads",
            "conformance-map",
            "script-tests",
            "compiler",
            "core-body-tests",
            "core-bodies",
            "conformance-rejections",
            "core-conformance-rejections",
            "conformance-cpp",
            "core-conformance-cpp",
            "core-run-output",
        ]
    );

    let compiler = step_of(&r, "compiler");
    let compiler_run = compiler.run_for(Platform::Linux).unwrap();
    let pins = r
        .git_dependencies
        .iter()
        .map(|dep| {
            (
                dep.name.as_str(),
                dep.repo.as_str(),
                dep.rev.as_str(),
                dep.cargo,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        pins,
        [
            (
                "compiler",
                "hgl-compiler",
                "3a9cdf1827a748a2eefb5dacd7b457383686f46b",
                true
            ),
            (
                "core",
                "hgl_core",
                "c4c4a48aef5a6e1f2171c5f59b54f5165ed48ff7",
                false
            ),
        ]
    );
    assert!(compiler.needs().contains(&Need::Git("compiler".into())));
    assert!(compiler.needs().contains(&Need::Git("core".into())));
    assert!(
        compiler_run.contains("clone --quiet --no-local --template= -- \"$HGL_AI_GIT_COMPILER\"")
            && compiler_run.contains("config submodule.spec/hgl_core.url \"$HGL_AI_GIT_CORE\""),
        "{compiler_run}"
    );
    assert!(
        compiler.needs().contains(&Need::Tool("flock".into())),
        "compiler declares its cache lock"
    );
    assert!(
        compiler_run.contains("crates/hgl_hgraph/ci/unsupported_cases.toml")
            && !compiler_run.contains("crates/hgl_cpp"),
        "{compiler_run}"
    );
    // hgl-ai#1723: the rejection cases run on a release hgl; the cache name
    // keeps an older debug binary at the same pin from being reused.
    assert!(
        compiler_run.contains("cargo build --release --locked --bin hgl")
            && compiler_run.contains("hgl-compiler-target/release/hgl")
            && compiler_run.contains("compiler-release-$PIN")
            && !compiler_run.contains("debug/hgl")
            && !compiler_run.contains("t=\"$cache/compiler-$PIN\""),
        "{compiler_run}"
    );
    // hgl-ai#1722: one CMake job at a time in the C++ conformance step.
    assert_eq!(
        step_of(&r, "conformance-cpp")
            .env
            .get("CMAKE_BUILD_PARALLEL_LEVEL")
            .map(String::as_str),
        Some("1")
    );
    let conformance_run = step_of(&r, "conformance-cpp")
        .run_for(Platform::Linux)
        .unwrap();
    assert!(
        conformance_run.contains("--target hgraph") && !conformance_run.contains("--target cpp"),
        "{conformance_run}"
    );
    let core_conformance_run = step_of(&r, "core-conformance-cpp")
        .run_for(Platform::Linux)
        .unwrap();
    assert!(
        core_conformance_run.contains("--target hgraph")
            && !core_conformance_run.contains("--target cpp")
            && core_conformance_run.contains("the hgraph target does not write (.+) yet")
            && !core_conformance_run.contains("the cpp target"),
        "{core_conformance_run}"
    );
    assert!(
        compiler.needs().contains(&Need::Sdk("hgraph-sdks".into())),
        "compiler needs sdk:hgraph-sdks"
    );
    assert!(
        compiler.needs().contains(&Need::Sdk("hgraph-deps".into())),
        "compiler needs sdk:hgraph-deps"
    );

    for name in [
        "conformance-rejections",
        "core-conformance-rejections",
        "conformance-cpp",
        "core-conformance-cpp",
    ] {
        let s = step_of(&r, name);
        assert_eq!(s.parser, ParserKind::HglTest, "{name}");
        assert!(
            s.needs().contains(&Need::Step("compiler".into())),
            "{name} needs step:compiler"
        );
    }

    assert_eq!(
        selected(&r, Platform::Linux, &["spec/formatting.md"]),
        ["rule-heads", "conformance-map"]
    );
    assert!(selected(&r, Platform::Linux, &["README.md"]).is_empty());
    assert_eq!(
        selected(&r, Platform::Linux, &["tests/conformance/README.md"]),
        ["conformance-map"],
        "conformance README edits run no compiler steps"
    );
    assert_eq!(
        selected(&r, Platform::Linux, &["tests/core_conformance/README.md"]),
        ["conformance-map"],
        "core_conformance README edits run no compiler steps"
    );
    assert_eq!(
        selected(&r, Platform::Linux, &["scripts/check_core_bodies.py"]),
        ["compiler", "core-body-tests", "core-bodies"]
    );
    // hgl_core#683: changed Python suites run in the gate, the body checker's
    // with the pinned compiler.
    for platform in [Platform::Linux, Platform::Macos] {
        assert_eq!(
            selected(&r, platform, &["scripts/test_check_core_bodies.py"]),
            ["script-tests", "compiler", "core-body-tests"]
        );
        assert_eq!(
            selected(&r, platform, &["scripts/check_case_names.py"]),
            ["script-tests"]
        );
    }
    assert_eq!(
        selected(
            &r,
            Platform::Linux,
            &["tests/conformance/language/rejected/formatting.hgl"]
        ),
        [
            "conformance-map",
            "compiler",
            "conformance-rejections",
            "conformance-cpp",
        ]
    );
    assert_eq!(
        selected(
            &r,
            Platform::Linux,
            &["tests/conformance/runtime/cache.hgl"]
        ),
        ["conformance-map", "compiler", "conformance-cpp"]
    );
    assert_eq!(
        selected(&r, Platform::Linux, &["tests/core_conformance/lists.hgl"]),
        [
            "conformance-map",
            "compiler",
            "core-conformance-rejections",
            "core-conformance-cpp",
            "core-run-output",
        ]
    );
    assert_eq!(
        selected(&r, Platform::Linux, &["hgl/core/core.hgl"]),
        [
            "compiler",
            "core-bodies",
            "conformance-rejections",
            "core-conformance-rejections",
            "conformance-cpp",
            "core-conformance-cpp",
            "core-run-output",
        ]
    );
}

/// hgl-ai#1940: hgl_core runs the run-output checker and its unit tests on Linux
/// with the compiler step's environment, gated to Core, native, core_conformance
/// cases/expectations, the checker and recipes.
#[test]
fn hgl_core_run_output_step_and_selection() {
    use hgl_ai_build::recipe::{Need, ParserKind};
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl_core.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();

    let step = step_of(&r, "core-run-output");
    assert_eq!(step.platforms.as_deref(), Some(&[Platform::Linux][..]));
    assert_eq!(step.cargo_group.as_deref(), Some("core-run-output"));
    assert_eq!(step.memcap_gb, Some(20));
    assert_eq!(step.time.as_deref(), Some("30m"));
    assert_eq!(step.parser, ParserKind::Lines);
    assert_eq!(
        step.needs(),
        vec![
            Need::Tool("python3".into()),
            Need::Step("compiler".into()),
            Need::Sdk("hgraph-deps".into()),
            Need::Tool("g++-15".into()),
        ]
    );
    assert_eq!(step.env, step_of(&r, "core-conformance-cpp").env);

    let run = step.run_for(Platform::Linux).unwrap();
    assert!(
        run.contains("env_file=\"$HGL_AI_BUILD_DIR/hgl-core-compiler.env\"")
            && run.contains("export HGL_HGRAPH_SDK=\"$sdk\"")
            && run.contains("python3 -B scripts/test_check_run_output.py")
            && run.contains(
                "python3 -B scripts/check_run_output.py --hgl \"$hgl\" --keep \"$HGL_AI_BUILD_DIR/core-run-output\""
            ),
        "{run}"
    );

    assert_eq!(
        selected(
            &r,
            Platform::Linux,
            &["tests/core_conformance/run_output.json"]
        ),
        ["conformance-map", "compiler", "core-run-output"]
    );
    let checker = "scripts/check_run_output.py";
    assert_eq!(
        selected(&r, Platform::Linux, &[checker]),
        ["compiler", "core-run-output"]
    );
    assert!(
        selected(&r, Platform::Macos, &[checker]).is_empty(),
        "{checker} does not select macOS compiler"
    );
    // The checker's unit tests use a fake compiler (hgl_core#683).
    for platform in [Platform::Linux, Platform::Macos] {
        assert_eq!(
            selected(&r, platform, &["scripts/test_check_run_output.py"]),
            ["script-tests"]
        );
    }
    assert!(
        selected(
            &r,
            Platform::Macos,
            &["tests/core_conformance/run_output.json"]
        )
        .is_empty()
    );
    assert_eq!(
        selected(&r, Platform::Linux, &["native/core/print.cpp"]),
        [
            "compiler",
            "conformance-cpp",
            "core-conformance-cpp",
            "core-run-output",
        ]
    );
    assert_eq!(
        selected(&r, Platform::Linux, &["tests/core_conformance/README.md"]),
        ["conformance-map"]
    );
}

/// hgl-ai#1771: hgl_std runs `hgl test --target hgraph` on Linux with
/// Core's compiler pin and Core's compiler step (so one cached release build
/// serves both recipes), and takes the SDK and deps from the builder's sdk
/// table.
#[test]
fn hgl_std_recipe_shares_core_compiler_and_runs_hgraph_tests() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes");
    let load = |f: &str| Recipe::parse(&std::fs::read_to_string(dir.join(f)).unwrap()).unwrap();
    let (core, std) = (load("hgl_core.toml"), load("hgl_std.toml"));
    assert_eq!(std.repo, "hgl_std");

    let pins = |r: &Recipe| {
        r.git_dependencies
            .iter()
            .map(|d| (d.name.clone(), d.repo.clone(), d.rev.clone(), d.cargo))
            .collect::<Vec<_>>()
    };
    assert_eq!(pins(&std), pins(&core), "one compiler pin for Core and std");

    // The same script, so the cache directory, lock and layout are Core's: a
    // build by either recipe satisfies the other.
    let (core_compiler, std_compiler) = (step_of(&core, "compiler"), step_of(&std, "compiler"));
    assert_eq!(
        std_compiler.run_for(Platform::Linux),
        core_compiler.run_for(Platform::Linux),
        "hgl_std's compiler step is hgl_core's"
    );
    assert_eq!(std_compiler.needs, core_compiler.needs);
    assert_eq!(std_compiler.env, core_compiler.env);
    assert_eq!(std_compiler.cargo_group, core_compiler.cargo_group);
    assert_eq!(std_compiler.memcap_gb, core_compiler.memcap_gb);
    assert_eq!(std_compiler.time, core_compiler.time);
    assert_eq!(std_compiler.parser, core_compiler.parser);
    assert_eq!(std_compiler.platforms, Some(vec![Platform::Linux]));

    let names = |r: &Recipe, p| {
        r.plan(p, None)
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&std, Platform::Linux),
        ["compiler", "tests-cpp", "native-cpp"]
    );
    assert!(names(&std, Platform::Macos).is_empty());
    assert!(names(&std, Platform::Windows).is_empty());

    let tests = step_of(&std, "tests-cpp");
    let run = tests.run_for(Platform::Linux).unwrap();
    // hgl-ai#3313: roots given as arguments hide hgl.toml, and with it the
    // library's native provider.
    assert!(
        run.contains("\"$hgl\" test --target hgraph\n")
            && run.contains("sed -n 's/^HGL_HGRAPH_SDK=//p'")
            && run.contains("export HGL_HGRAPH_SDK=\"$sdk\""),
        "{run}"
    );
    assert_eq!(
        tests.env.get("HGL_HGRAPH_DEPS").map(String::as_str),
        Some("$HGL_SDK_HGRAPH_DEPS")
    );
    assert!(tests.needs().contains(&Need::Step("compiler".into())));
    assert!(tests.needs().contains(&Need::Sdk("hgraph-deps".into())));
    assert_eq!(tests.parser, hgl_ai_build::recipe::ParserKind::HglTest);

    assert!(selected(&std, Platform::Linux, &["README.md"]).is_empty());
    assert!(selected(&std, Platform::Linux, &["spec/modules.md"]).is_empty());
    // hgl_std#45: native sources build with the library's HGL tests and run
    // their own C++ tests, which need only a C++ compiler.
    let native = step_of(&std, "native-cpp");
    let run = native.run_for(Platform::Linux).unwrap();
    assert!(
        run.contains("find tests/native -name '*_test.cpp' ")
            && run.contains("g++-15 -std=c++20 ")
            && run.contains("\"native/${path%_test.cpp}.cpp\" \"$test\"")
            && run.contains("\n  \"$HGL_AI_BUILD_DIR/native_test\" < /dev/null\n"),
        "{run}"
    );
    assert_eq!(native.needs(), [Need::Tool("g++-15".into())]);
    assert_eq!(
        selected(
            &std,
            Platform::Linux,
            &["native/hgraph/std/line_reader.cpp"]
        ),
        ["compiler", "tests-cpp", "native-cpp"]
    );
    assert_eq!(
        selected(
            &std,
            Platform::Linux,
            &["tests/native/hgraph/std/line_reader_test.cpp"]
        ),
        ["native-cpp"]
    );
    assert_eq!(
        selected(&std, Platform::Linux, &["tests/stream.hgl"]),
        ["compiler", "tests-cpp"]
    );
    assert_eq!(
        selected(&std, Platform::Linux, &["hgl/std/collection.hgl"]),
        ["compiler", "tests-cpp"]
    );
}

/// hgl-ai#3077: the step may skip only a tree with no native code at all, so
/// losing the tests of native sources cannot pass.
#[cfg(feature = "integration-tests")]
#[test]
fn hgl_std_native_step_skips_only_a_tree_without_native_code() {
    use hgl_ai_proto::build::Platform;
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    let recipe = Recipe::parse(include_str!("../../../recipes/hgl_std.toml")).unwrap();
    let run = step_of(&recipe, "native-cpp")
        .run_for(Platform::Linux)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    // A compiler that needs its sources and leaves a passing test program.
    let compiler = bin.join("g++-15");
    fs::write(
        &compiler,
        r#"#!/bin/sh
while [ "$1" != -o ]; do
  case $1 in *.cpp) [ -f "$1" ] || exit 1 ;; esac
  shift
done
printf '#!/bin/sh\necho ran\n' > "$2"
chmod +x "$2"
"#,
    )
    .unwrap();
    fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());

    let source = "native/lib/io/reader.cpp";
    let header = "native/lib/io/reader.hpp";
    let test = "tests/native/lib/io/reader_test.cpp";
    let renamed = "tests/native/lib/io/reader_tests.cpp";
    for (files, passes, ran) in [
        (&[][..], true, false),
        (&["native/README.md"], true, false),
        (&[source], false, false),
        (&[header], false, false),
        (&[source, renamed], false, false),
        (&[test], false, false),
        (&[source, header, test], true, true),
    ] {
        let tree = tempfile::tempdir().unwrap();
        for file in files {
            let file = tree.path().join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        let out = Command::new("sh")
            .args(["-c", run])
            .current_dir(tree.path())
            .env("PATH", &path)
            .env("HGL_AI_BUILD_DIR", tree.path())
            .output()
            .unwrap();
        assert_eq!(out.status.success(), passes, "{files:?}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.contains("ran\n"), ran, "{files:?}: {out:?}");
    }
}

/// hgl-ai#1289: hgl_core runs the conformance-map regression suite and map check
/// on Linux without a file guard or compiler prerequisite, selects on Core/pinned
/// spec, both conformance trees, both checker scripts, .gitmodules, and the recipe,
/// and keeps real-time test execution opt-in.
#[test]
fn hgl_core_conformance_map_step_and_selection() {
    use hgl_ai_build::recipe::{Need, ParserKind};
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl_core.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();

    // hgl-ai#1750: the generated map and the step that checks it.
    assert_eq!(r.generated.len(), 1);
    assert_eq!(r.generated[0].step, "conformance-map");
    assert_eq!(r.generated[0].paths, ["tests/conformance/rule-map.json"]);

    let step = step_of(&r, "conformance-map");
    assert_eq!(step.platforms.as_deref(), Some(&[Platform::Linux][..]));
    assert_eq!(step.memcap_gb, Some(2));
    assert_eq!(step.parser, ParserKind::Lines);
    assert_eq!(
        step.needs(),
        vec![Need::Tool("python3".into()), Need::Tool("git".into())]
    );

    let run = step.run_for(Platform::Linux).unwrap();
    assert!(
        run.contains("python3 -B scripts/test_check_conformance.py")
            && run.contains("python3 -B scripts/check_conformance.py --check"),
        "{run}"
    );
    assert!(
        !run.contains("-f scripts/check_conformance.py"),
        "conformance-map must not guard against a missing script: {run}"
    );
    assert!(
        !run.contains("--target") && !run.contains("integration_test"),
        "conformance-map must not execute real-time or compiler suites: {run}"
    );

    assert_eq!(
        selected(&r, Platform::Linux, &["spec/pinned-spec"]),
        ["rule-heads", "conformance-map"]
    );
    for path in [
        ".gitmodules",
        "scripts/check_conformance.py",
        "tests/conformance/rule-map.json",
    ] {
        assert_eq!(
            selected(&r, Platform::Linux, &[path]),
            ["conformance-map"],
            "{path} selects only conformance-map"
        );
    }
    assert_eq!(
        selected(&r, Platform::Linux, &["scripts/test_check_conformance.py"]),
        ["conformance-map", "script-tests"]
    );
    assert_eq!(
        selected(&r, Platform::Linux, &["recipes/hgl_core.toml"]),
        [
            "conformance-map",
            "script-tests",
            "compiler",
            "core-body-tests",
            "core-bodies",
            "conformance-rejections",
            "core-conformance-rejections",
            "conformance-cpp",
            "core-conformance-cpp",
            "core-run-output",
        ]
    );
    assert!(selected(&r, Platform::Linux, &["explanations/overview.md"]).is_empty());
}

/// hgl-ai#1291: relocated language and ordinary runtime cases select their execution
/// steps recursively, including multi-module providers. Rejected programs can retain
/// executable cases, so rejected providers select both suites. Real-time remains opt-in.
#[test]
fn hgl_core_conformance_execution_selection() {
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl_core.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();

    for (path, expected) in [
        (
            "tests/conformance/language/accepted/case.hgl",
            &["conformance-map", "compiler", "conformance-cpp"][..],
        ),
        (
            "tests/conformance/language/accepted/programs/mixed/provider.hgl",
            &["conformance-map", "compiler", "conformance-cpp"][..],
        ),
        (
            "tests/conformance/language/rejected/case.hgl",
            &[
                "conformance-map",
                "compiler",
                "conformance-rejections",
                "conformance-cpp",
            ][..],
        ),
        (
            "tests/conformance/language/rejected/programs/mixed/provider.hgl",
            &[
                "conformance-map",
                "compiler",
                "conformance-rejections",
                "conformance-cpp",
            ][..],
        ),
        (
            "tests/conformance/runtime/case.hgl",
            &["conformance-map", "compiler", "conformance-cpp"][..],
        ),
    ] {
        assert_eq!(selected(&r, Platform::Linux, &[path]), expected, "{path}");
    }
    assert_eq!(
        selected(
            &r,
            Platform::Linux,
            &["tests/conformance/runtime/realtime/case.hgl"]
        ),
        ["conformance-map", "compiler"],
        "real-time execution remains opt-in"
    );
}

/// hgl-ai#2932: a pass may follow the base's tree only where every command the step runs was
/// read and uses the base's files alone. Audit a step before you add it here.
#[test]
fn only_audited_comparisons_follow_the_bases_tree() {
    let read = |text| Recipe::parse(text).unwrap();
    let ai = read(include_str!("../../../recipes/hgl-ai.toml"));
    let compiler = read(include_str!("../../../recipes/hgl-compiler.toml"));
    let steps = |recipe: &Recipe, opted: bool| -> Vec<String> {
        recipe
            .steps
            .iter()
            .filter(|s| s.requires_base() && s.compares_base_tree() == opted)
            .map(|s| s.name.clone())
            .collect()
    };
    assert_eq!(steps(&ai, true), ["test-schedule", "structure"]);
    // `units/checks change` finds a batch's members by commit ancestry.
    assert_eq!(steps(&ai, false), ["v3", "v3-hub"]);
    assert_eq!(steps(&compiler, true), ["check-analyser-layers"]);
    assert_eq!(steps(&compiler, false), [""; 0]);
}

#[test]
fn hgl_ai_recipe_reuses_compatible_outputs_and_keeps_fixture_layouts() {
    use hgl_ai_proto::build::Platform;
    let recipe = Recipe::parse(include_str!("../../../recipes/hgl-ai.toml")).unwrap();
    let group = |name| {
        step_of(&recipe, name)
            .cargo_group
            .as_deref()
            .unwrap_or("default")
    };
    // Reuse the workspace step's Git comparison for both fixture filters.
    let workspace = step_of(&recipe, "test");
    for name in ["git-fixtures-integration", "process-fixtures-integration"] {
        let fixture = step_of(&recipe, name);
        assert_eq!(fixture.paths, workspace.paths, "{name}");
        assert_eq!(
            fixture.env.get("HGL_AI_TEST_SELECT").map(String::as_str),
            Some("changed-paths")
        );
    }
    for platform in [Platform::Linux, Platform::Macos] {
        // Every build_cli case can observe the enclosing checkout via CARGO_TARGET_TMPDIR.
        for (name, targets) in [
            ("build_cli", "--test build_cli"),
            (
                "hgl-ai-cli-integration",
                "--test bridge_cli --test build_cli --test bus_cli -- --show-output",
            ),
        ] {
            let run = step_of(&recipe, name).run_for(platform).unwrap();
            assert_eq!(
                run.split_once("cargo test ").unwrap().1.trim(),
                format!("-p hgl-ai --locked --features integration-tests {targets}"),
                "keep {name} unfiltered on {platform:?}"
            );
        }
        let live = step_of(&recipe, "gh-live-integration");
        let gate = step_of(&recipe, "gh-gate-integration");
        assert_eq!(live.paths, gate.paths);
        for filter in gate
            .run_for(platform)
            .unwrap()
            .split_whitespace()
            .filter(|f| f.starts_with("live_tests::"))
        {
            assert!(
                live.run_for(platform)
                    .unwrap()
                    .contains(&format!("--skip {filter} ")),
                "repeated live case {filter}"
            );
        }
        assert_ne!(group("test-schedule"), group("test"));
        assert_eq!(group("test-schedule"), group("git-fixtures-integration"));
        assert_eq!(group("release-profile-override-integration"), "checks");
        let plan = recipe.plan(platform, None).unwrap();
        assert!(
            plan.iter()
                .take_while(|s| s.parallel_safe)
                .any(|s| s.name == "test-schedule")
        );
        assert!(
            step_of(&recipe, "test-schedule")
                .run_for(platform)
                .unwrap()
                .contains("hgl-ai-ci -- test-schedule")
        );
        for step in plan {
            let run = step.run_for(platform).unwrap();
            if run.contains("-p hgl-ai-ci")
                && !run.contains("-- image context")
                && !matches!(step.name.as_str(), "test" | "test-schedule")
            {
                assert_eq!(group(&step.name), "checks", "{}", step.name);
            }
            if run.contains("CARGO_TARGET_DIR=") || run.contains("CARGO_BUILD_BUILD_DIR=") {
                assert_eq!(step.name, "build_cli");
            }
            if run.contains("-p hgl-ai-gh ") {
                assert_eq!(group(&step.name), "default");
            }
        }
        for (name, target, expected) in [
            (
                "process-fixtures-integration",
                "hgl_compiler_layer_check",
                "default",
            ),
            ("build_cli", "--test build_cli", "checkout-target"),
            ("hgl-ai-cli-integration", "--test build_cli", "default"),
            ("install-lock-integration", "--test install_lock", "default"),
            (
                "closed-stdout-integration",
                "--test closed_stdout",
                "default",
            ),
            (
                "gh-gate-integration",
                "gate::owner_questions::tests",
                "default",
            ),
        ] {
            let run = step_of(&recipe, name).run_for(platform).unwrap();
            assert_eq!(group(name), expected);
            assert!(
                run.contains("--features integration-tests") && run.contains(target),
                "{name}"
            );
            assert_eq!(
                run.contains("CARGO_TARGET_DIR=target CARGO_BUILD_BUILD_DIR=target"),
                name == "build_cli"
            );
        }
    }
}

#[test]
fn hgl_ai_v2_integration_steps_run_on_nightly_release_and_request() {
    use hgl_ai_build_client::selection::plan_by;
    use hgl_ai_proto::build::{Platform, StepSelection, Trigger};
    let recipe = Recipe::parse(include_str!("../../../recipes/hgl-ai.toml")).unwrap();
    let pr = Trigger::PullRequest {
        base: None,
        full: true,
    };
    let ordinary = [
        "test",
        "clippy",
        "web",
        "fmt",
        "deployment-literals",
        "structure",
        "test-time",
        "test-sleeps",
        "timer-loops",
        "release-profile-override-integration",
    ];
    for platform in [Platform::Linux, Platform::Macos] {
        let plan = recipe.plan(platform, None).unwrap();
        let v2_tests: Vec<_> = plan
            .into_iter()
            .filter(|step| {
                !step.name.starts_with("v3") && step.name != "package-x86_64-unknown-linux-musl"
            })
            .collect();
        for trigger in [&pr, &Trigger::Full, &Trigger::WorkflowDispatch] {
            let selected: Vec<_> = plan_by(v2_tests.clone(), trigger, |_| StepSelection::Matched)
                .into_iter()
                .filter(|(_, plan)| !plan.is_skipped())
                .map(|(step, _)| step.name.as_str())
                .collect();
            assert_eq!(selected, ordinary, "{platform:?} on {trigger:?}");
        }
        for trigger in [Trigger::Nightly, Trigger::ReleaseTag, Trigger::Manual] {
            for (step, plan) in plan_by(v2_tests.clone(), &trigger, |_| StepSelection::Unrelated) {
                assert!(
                    !plan.is_skipped(),
                    "{} on {platform:?} for {trigger:?}",
                    step.name
                );
            }
        }
    }
}

/// hgl-ai#1698 (r25): a shared Rust input selects the workspace `test` step, which asks
/// for its changed paths, so a change to it alone never skips the suite; the runner then
/// widens to the full suite. Lint and format follow the toolchain too.
fn check_shared_rust_inputs() {
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl-ai.toml");
    let mut r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    // Limit the Git comparison to the steps under test.
    let steps = ["test", "clippy", "fmt"];
    r.steps.retain(|s| steps.contains(&s.name.as_str()));
    let test = r.steps.iter().find(|s| s.name == "test").unwrap();
    assert_eq!(
        test.env.get("HGL_AI_TEST_SELECT").map(String::as_str),
        Some("changed-paths")
    );
    for shared in [
        "rust-toolchain.toml",
        "rust-toolchain",
        "Cargo.lock",
        "Cargo.toml",
        "crates/bus/Cargo.toml",
        ".cargo/config.toml",
        "crates/config/build.rs",
        "crates/build/tests/recipes.rs",
        "recipes/hgl-ai.toml",
    ] {
        for platform in [Platform::Linux, Platform::Macos] {
            let picked = selected(&r, platform, &[shared]);
            for step in steps {
                assert!(
                    picked.iter().any(|s| s == step),
                    "{shared} on {platform}: {step} not in {picked:?}"
                );
            }
        }
    }
}

#[cfg(not(feature = "integration-tests"))]
#[test]
fn shared_rust_inputs_select_the_test_step_scripted() {
    check_shared_rust_inputs();
}

// Only the feature-enabled version of selected() checks each decision with Git.
#[cfg(feature = "integration-tests")]
#[test]
fn hgl_ai_shared_rust_inputs_select_the_test_step() {
    check_shared_rust_inputs();
}

#[cfg(feature = "integration-tests")]
#[test]
fn hgl_ai_shared_rust_inputs_select_the_test_step_with_git_exclusions() {
    use hgl_ai_proto::build::Platform;
    let mut r = Recipe::parse(include_str!("../../../recipes/hgl-ai.toml")).unwrap();
    r.steps.retain(|s| s.name == "test");
    // The planner excludes both a named input and an inert path from the
    // unnamed-file fallback. Only the input matches the step itself.
    r.inert = Some(vec!["docs/guide.md".into()]);
    assert_eq!(selected(&r, Platform::Linux, &["Cargo.lock"]), ["test"]);
    assert!(selected(&r, Platform::Linux, &["docs/guide.md"]).is_empty());
    assert_eq!(selected(&r, Platform::Linux, &["unknown"]), ["test"]);
}

/// hgl-ai#2382: a v3 change runs the two v3 steps and, of v2's, only the two that run
/// for every change; a v2 change runs neither v3 step; and only a pull request runs
/// them. The integration tier runs on a nightly and a release only (hgl-ai#3362).
#[test]
fn hgl_ai_v3_steps_gate_a_v3_change_alone() {
    use hgl_ai_proto::build::{Platform, Trigger};
    let r = Recipe::parse(include_str!("../../../recipes/hgl-ai.toml")).unwrap();
    let always = ["deployment-literals", "structure"];
    let pr = Trigger::PullRequest {
        base: None,
        full: true,
    };
    for changed in [
        "units/tree/src/lib.rs",
        "units/rules/Cargo.lock",
        "kit/src/lib.rs",
        "contracts/common/envelope.v1.schema.json",
        "units/README.md",
    ] {
        for (platform, v3) in [
            (Platform::Linux, &["v3", "v3-hub"][..]),
            (Platform::Macos, &["v3"][..]),
        ] {
            let mut wanted: Vec<_> = always.iter().chain(v3).map(|s| s.to_string()).collect();
            wanted.sort();
            let mut picked = selected(&r, platform, &[changed]);
            picked.retain(|name| step_of(&r, name).trigger_skip(&pr).is_none());
            picked.sort();
            assert_eq!(picked, wanted, "{changed} on {platform}");
        }
    }
    for changed in [
        "crates/bus/src/lib.rs",
        "Cargo.lock",
        "ci/fixtures.sh",
        "docs/build.md",
    ] {
        let picked = selected(&r, Platform::Linux, &[changed]);
        assert!(
            !picked.iter().any(|s| s.starts_with("v3")),
            "{changed}: {picked:?}"
        );
    }
    for name in ["v3", "v3-hub"] {
        let step = step_of(&r, name);
        assert!(step.trigger_skip(&pr).is_none(), "{name}");
        for trigger in [Trigger::Full, Trigger::Nightly, Trigger::ReleaseTag] {
            assert!(
                step.trigger_skip(&trigger).is_some(),
                "{name} on {trigger:?}"
            );
        }
        let run = step.run_for(Platform::Linux).unwrap();
        assert!(
            run.contains("skipped: no v3 gate script in this checkout"),
            "{run}"
        );
        assert_eq!(run.contains("sh ci/v3-gate.sh --hub"), name == "v3-hub");
    }
    assert_eq!(
        step_of(&r, "v3-hub").platforms.as_deref(),
        Some(&[Platform::Linux][..])
    );
    let tier = "sh ci/v3-gate.sh --integration";
    let proof =
        "cargo fetch --locked --manifest-path units/checks/Cargo.toml && sh ci/v3-gate-test.sh";
    for (name, run, platforms) in [
        (
            "v3-integration",
            tier.to_owned(),
            &[Platform::Linux, Platform::Macos][..],
        ),
        (
            "v3-hub-integration",
            format!("{tier} --hub"),
            &[Platform::Linux],
        ),
        (
            "v3-landing-integration",
            format!("{tier} --hub landing"),
            &[Platform::Linux],
        ),
        (
            "v3-pack",
            "sh ci/v3-gate.sh --pack".to_owned(),
            &[Platform::Linux],
        ),
        ("v3-gate-integration", proof.to_owned(), &[Platform::Linux]),
    ] {
        let step = step_of(&r, name);
        assert_eq!(step.platforms.as_deref(), Some(platforms), "{name}");
        assert_eq!(step.run_for(Platform::Linux).unwrap(), run, "{name}");
        for trigger in [Trigger::Nightly, Trigger::ReleaseTag] {
            assert!(step.trigger_skip(&trigger).is_none(), "{name}");
        }
        for trigger in [&pr, &Trigger::Full] {
            assert!(step.trigger_skip(trigger).is_some(), "{name}");
        }
    }
}

/// hgl-ai#1449 (owner ruling on hgl-ai#1444): hgl-ai's own farm code is Rust, so no
/// step of its recipe declares or runs Python or Perl.
#[test]
fn hgl_ai_recipe_needs_neither_python_nor_perl() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl-ai.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    for platform in [Platform::Linux, Platform::Macos] {
        for step in r.plan(platform, None).unwrap() {
            let interpreter = |word: &str| word.starts_with("python") || word == "perl";
            assert!(
                !step
                    .needs()
                    .iter()
                    .any(|n| matches!(n, Need::Tool(t) if interpreter(t))),
                "{}: {:?}",
                step.name,
                step.needs()
            );
            let run = step.run_for(platform).unwrap();
            // Words as commands are named; `Python-era` in a message is another word.
            let words = run.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'));
            assert!(!words.into_iter().any(interpreter), "{}: {run}", step.name);
        }
    }
}

/// Calls `f(tokens, i)` for every token position in `stream`, at every nesting depth.
fn walk(stream: proc_macro2::TokenStream, f: &mut dyn FnMut(&[proc_macro2::TokenTree], usize)) {
    use proc_macro2::TokenTree;
    let tokens: Vec<_> = stream.into_iter().collect();
    for i in 0..tokens.len() {
        f(&tokens, i);
        if let TokenTree::Group(g) = &tokens[i] {
            walk(g.stream(), f);
        }
    }
}

fn lex(src: &str) -> Result<proc_macro2::TokenStream, String> {
    src.parse().map_err(|e| format!("not lexable as Rust: {e}"))
}

/// Whether `tokens[i]` is the punctuation `c`.
fn is_punct(tokens: &[proc_macro2::TokenTree], i: usize, c: char) -> bool {
    matches!(tokens.get(i), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == c)
}

/// The identifier at `tokens[i]`.
fn ident(tokens: &[proc_macro2::TokenTree], i: usize) -> Option<String> {
    match tokens.get(i) {
        // `r#part` names the same item as `part`.
        Some(proc_macro2::TokenTree::Ident(id)) => {
            let s = id.to_string();
            Some(s.strip_prefix("r#").unwrap_or(&s).to_string())
        }
        _ => None,
    }
}

/// The text of a plain or raw string literal with no escape.
fn string_literal(token: Option<&proc_macro2::TokenTree>) -> Option<String> {
    let Some(proc_macro2::TokenTree::Literal(l)) = token else {
        return None;
    };
    let s = l.to_string();
    if let Some(body) = s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        return (!body.contains('\\')).then(|| body.to_string());
    }
    let raw = s.strip_prefix('r')?;
    let hashes = raw.len() - raw.trim_start_matches('#').len();
    let inner = raw[hashes..].strip_prefix('"')?;
    let inner = inner.strip_suffix(&format!("\"{}", "#".repeat(hashes)))?;
    Some(inner.to_string())
}

/// The path an `include_*!` argument names, as a template: a string literal as written,
/// or `concat!` of literals, `env!("OUT_DIR")` (`$OUT_DIR`), `env!("CARGO_MANIFEST_DIR")`
/// (`$CARGO_MANIFEST_DIR`) and macro parameters (`$$`). None for anything else.
fn include_template(args: proc_macro2::TokenStream) -> Option<String> {
    use proc_macro2::TokenTree;
    let t: Vec<_> = args.into_iter().collect();
    if t.len() == 1 {
        return string_literal(t.first());
    }
    let (true, true, Some(TokenTree::Group(g))) =
        (ident(&t, 0)? == "concat", is_punct(&t, 1, '!'), t.get(2))
    else {
        return None;
    };
    if t.len() != 3 {
        return None;
    }
    let p: Vec<_> = g.stream().into_iter().collect();
    let mut out = String::new();
    let mut k = 0;
    while k < p.len() {
        if let Some(s) = string_literal(p.get(k)) {
            out.push_str(&s);
            k += 1;
        } else if ident(&p, k).as_deref() == Some("env") && is_punct(&p, k + 1, '!') {
            let Some(TokenTree::Group(v)) = p.get(k + 2) else {
                return None;
            };
            let v: Vec<_> = v.stream().into_iter().collect();
            match string_literal(v.first()).filter(|_| v.len() == 1)?.as_str() {
                var @ ("OUT_DIR" | "CARGO_MANIFEST_DIR") => out.push_str(&format!("${var}")),
                _ => return None,
            }
            k += 3;
        } else if is_punct(&p, k, '$') && ident(&p, k + 1).is_some() {
            out.push_str("$$");
            k += 2;
        } else {
            return None;
        }
        if k < p.len() {
            if !is_punct(&p, k, ',') {
                return None;
            }
            k += 1;
        }
    }
    Some(out)
}

/// The paths a Rust source compiles in with `include_str!`, `include_bytes!` or
/// `include!`, as templates (see `include_template`), found in the token tree: comments,
/// whitespace, line breaks, nesting and string forms are the compiler-grade lexer's
/// concern. A call whose argument is not recognised is an error, so a new form cannot
/// silently escape the check.
fn included_paths(src: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut bad = None;
    walk(lex(src)?, &mut |t, i| {
        let Some(name) = ident(t, i) else { return };
        let Some(proc_macro2::TokenTree::Group(g)) = t.get(i + 2) else {
            return;
        };
        if !matches!(name.as_str(), "include_str" | "include_bytes" | "include")
            || !is_punct(t, i + 1, '!')
        {
            return;
        }
        match include_template(g.stream()) {
            Some(p) => out.push(p),
            None => {
                let args: String = g.stream().to_string().chars().take(80).collect();
                bad.get_or_insert(format!("unrecognised {name}!({args})"));
            }
        }
    });
    bad.map_or(Ok(out), Err)
}

#[test]
fn included_paths_reads_every_supported_form_and_refuses_the_rest() {
    let src = r##"
        // include_str!("../comment.md")
        /* include_str!("../block.md") */
        const S: &str = "include_str!(\"../string.md\")";
        const A: &str = include_str!("../a.md");
        const B: &str = include_str!(
            "../multi/line.md"
        );
        const C: &str = include_str! ( r#"../raw.md"# );
        const D: &[u8] = include_bytes!{ "../bytes.bin" };
        const Q: char = '"'; fn f<'a>(_: &'a str) {}
        include!("gen.rs");
        const G: &str = include_str!(/* c */ "../c1.md");
        const H: &str = include_str! /* c */ ( // c
            "../c2.md" /* c */);
        const I: &str = include_str /* c */ ! /* /* nested */ */ ("../c3.md");
        const J: &str = include_str!(concat!( /* c */ "../c4", // c
            ".md" /* c */, ));
        const K: &[u8] = br#"x" /* "#; const L: &str = include_str!("../after.md");
        mod m { fn g() { assert!(x.contains(include_str!("../nested.md"))); } }
        const M: &str = r#include_str!(r#concat!("../r1", ".md"));
        const E: &str = include_str!(concat!(env!("OUT_DIR"), "/x.toml"));
        const F: &str = include_str!(concat!("profiles/", $part, ".sb"));
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/short.rs"
        ));
    "##;
    assert_eq!(
        included_paths(src).unwrap(),
        [
            "../a.md",
            "../multi/line.md",
            "../raw.md",
            "../bytes.bin",
            "gen.rs",
            "../c1.md",
            "../c2.md",
            "../c3.md",
            "../c4.md",
            "../after.md",
            "../nested.md",
            "../r1.md",
            "$OUT_DIR/x.toml",
            "profiles/$$.sb",
            "$CARGO_MANIFEST_DIR/tests/short.rs"
        ]
    );
    for bad in [
        r#"include_str!(concat!("../a", env!("P")));"#,
        "include_str!(\n    env!(\"P\"));",
        r#"include_str!(path());"#,
        r#"include_str!("../a\u{2e}md");"#,
        r#"include_str!(concat!("../a" "b"));"#,
        r#"include_str!();"#,
        r#"fn f() { include_str!(x) }"#,
    ] {
        assert!(included_paths(bad).is_err(), "{bad}");
    }
    assert!(included_paths("fn f( {").is_err());
}

/// The macros `macro_rules!` defines in `src`.
fn macros_defined(src: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    walk(lex(src)?, &mut |t, i| {
        if ident(t, i).as_deref() == Some("macro_rules") && is_punct(t, i + 1, '!') {
            names.extend(ident(t, i + 2));
        }
    });
    Ok(names)
}

/// The literal argument of every invocation of the macro `name` in `src`
/// (`name!("a")`, with any spacing or comments); any other invocation is an error, as a
/// macro-parameter path cannot be proved against arguments the test does not read.
fn macro_arguments(src: &str, name: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut bad = None;
    walk(lex(src)?, &mut |t, i| {
        if ident(t, i).as_deref() != Some(name) || !is_punct(t, i + 1, '!') {
            return;
        }
        // Only a delimited group after the bang is an invocation (`part != x` is not).
        let Some(proc_macro2::TokenTree::Group(g)) = t.get(i + 2) else {
            return;
        };
        let args: Vec<_> = g.stream().into_iter().collect();
        match (args.len(), string_literal(args.first())) {
            (1, Some(s)) => out.push(s),
            _ => {
                bad.get_or_insert(format!("unrecognised {name}! invocation"));
            }
        }
    });
    bad.map_or(Ok(out), Err)
}

/// The files outside `crates/` (relative to `root`) that the Rust sources under
/// `root/crates` compile in. A path with a macro parameter is expanded with each
/// literal argument any source gives the macros its file defines; one the test cannot
/// expand is an error.
fn included_outside_crates(root: &std::path::Path) -> std::collections::BTreeSet<String> {
    fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                sources(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    sources(&root.join("crates"), &mut files);
    let texts: Vec<_> = files
        .into_iter()
        .map(|f| {
            let text = std::fs::read_to_string(&f).unwrap();
            (f, text)
        })
        .collect();
    let mut outside = std::collections::BTreeSet::new();
    for (f, text) in &texts {
        let fail = |e: String| -> ! { panic!("{}: {e}", f.display()) };
        let targets = included_paths(text).unwrap_or_else(|e| fail(e));
        let manifest = f
            .ancestors()
            .find(|a| a.join("Cargo.toml").is_file())
            .unwrap();
        for target in targets {
            let mut paths = Vec::new();
            if target.starts_with("$OUT_DIR") {
                // Generated by the crate's build script, which names its own inputs.
                assert!(
                    manifest.join("build.rs").is_file(),
                    "{}: {target}",
                    f.display()
                );
            } else if let Some(rest) = target.strip_prefix("$CARGO_MANIFEST_DIR") {
                paths.push(manifest.join(rest.trim_start_matches('/')));
            } else if target.contains("$$") {
                let mut args = Vec::new();
                for name in macros_defined(text).unwrap_or_else(|e| fail(e)) {
                    for (_, other) in &texts {
                        args.extend(macro_arguments(other, &name).unwrap_or_else(|e| fail(e)));
                    }
                }
                if args.is_empty() {
                    fail(format!("{target}: no literal macro argument to expand it"));
                }
                for arg in args {
                    paths.push(f.parent().unwrap().join(target.replace("$$", &arg)));
                }
            } else {
                paths.push(f.parent().unwrap().join(&target));
            }
            for path in paths {
                let full = path
                    .canonicalize()
                    .unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
                let rel = full.strip_prefix(root).unwrap_or_else(|_| {
                    fail(format!("{} is outside the checkout", full.display()))
                });
                if !rel.starts_with("crates") {
                    outside.insert(rel.to_string_lossy().into_owned());
                }
            }
        }
    }
    outside
}

#[test]
fn included_outside_crates_expands_macro_parameters_and_reads_raw_byte_strings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let w = |p: &str, text: &str| {
        let p = root.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let found = || {
        included_outside_crates(&root)
            .into_iter()
            .collect::<Vec<_>>()
    };
    w("crates/c/Cargo.toml", "");
    w("crates/c/src/profiles/a.sb", "");
    w("docs/fixture.sb", "");
    w("docs/raw.sb", "");
    w("docs/after.md", "");
    // A raw byte string holding `/*` must not swallow the include after it.
    w(
        "crates/c/src/lib.rs",
        r##"
        const RAW: &[u8] = br#"x" /* "#;
        const AFTER: &str = include_str!("../../../docs/after.md");
        macro_rules! part { ($part:literal) => { include_str!(concat!("profiles/", $part, ".sb")) }; }
        const A: &str = part!("a");
        "##,
    );
    assert_eq!(found(), ["docs/after.md"]);
    // An argument that leaves `crates/` through the parameter is found, however the
    // invocation is spelled, and from another file of the crate.
    w(
        "crates/c/src/lib.rs",
        r#"
        macro_rules! part { ($part:literal) => { include_str!(concat!("profiles/", $part, ".sb")) }; }
        const A: &str = part!("a");
        const B: &str = part /* fixture */ !("../../../../docs/fixture");
        const C: &str = r#part!("../../../../docs/raw");
        "#,
    );
    assert_eq!(found(), ["docs/fixture.sb", "docs/raw.sb"]);
    w(
        "crates/c/src/lib.rs",
        r#"
        macro_rules! part { ($part:literal) => { include_str!(concat!("profiles/", $part, ".sb")) }; }
        "#,
    );
    w(
        "crates/c/src/other.rs",
        "const B: &str = part\n    !(\n  \"../../../../docs/fixture\" );",
    );
    assert_eq!(found(), ["docs/fixture.sb"]);
    assert_eq!(
        macro_arguments("part!(\"x\") part !{ r\"y\" } xpart!(1)", "part").unwrap(),
        ["x", "y"]
    );
    for bad in ["part!(x)", "part!(\"a\", 1)", "part!(\"a\\n\")", "part!()"] {
        assert!(macro_arguments(bad, "part").is_err(), "{bad}");
    }
}

/// hgl-ai#1700: a file outside `crates/` that Rust compiles in with `include_str!`
/// changes the `test` and `clippy` steps' results (`--all-targets`), so a change to
/// only that file selects both (a path-filtered gate build must not skip them).
#[test]
fn hgl_ai_test_step_paths_cover_every_included_file_outside_crates() {
    use hgl_ai_proto::build::Platform;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root.canonicalize().unwrap();
    let r =
        Recipe::parse(&std::fs::read_to_string(root.join("recipes/hgl-ai.toml")).unwrap()).unwrap();
    let outside = included_outside_crates(&root);
    assert!(outside.contains("docs/roles.md"), "{outside:?}");
    for rel in &outside {
        let steps = selected(&r, Platform::Linux, &[rel]);
        for step in ["test", "clippy"] {
            assert!(
                steps.contains(&step.to_string()),
                "{rel}: a change to it skips the {step} step"
            );
        }
    }
}

#[test]
fn only_the_linux_two_uid_check_needs_podman_for_hub_users() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let r =
        Recipe::parse(&std::fs::read_to_string(dir.join("recipes/hgl-ai.toml")).unwrap()).unwrap();
    let isolation = step_of(&r, "credential-isolation-integration");
    let podman = Need::Tool("podman".into());
    assert_eq!(isolation.platforms.as_deref(), Some(&[Platform::Linux][..]));
    assert!(isolation.needs().contains(&podman));
    for tool in [
        "jq", "flock", "unshare", "setpriv", "prlimit", "mount", "setsid",
    ] {
        assert!(isolation.needs().contains(&Need::Tool(tool.into())));
    }
    for changed in [
        "packaging/hub-deploy/common.sh",
        "packaging/hub-deploy/hgl-ai-deploy",
        "packaging/hub-deploy/bootstrap.sh",
        "packaging/hub-deploy/rehearse-bootstrap.sh",
        "packaging/hgl-approve-and-merge",
        "packaging/hgl-buildwatch",
        "packaging/hgl-builder-step",
    ] {
        assert!(
            selected(&r, Platform::Linux, &[changed])
                .contains(&"credential-isolation-integration".to_string())
        );
    }
    assert!(
        isolation
            .run_for(Platform::Linux)
            .unwrap()
            .contains("--test credential_isolation")
    );
    assert!(
        !step_of(&r, "install-hub-integration")
            .needs()
            .contains(&podman)
    );
}

/// hgl-ai#1109: the recipe builds the x86_64 Linux package the release publishes,
/// through the script `release.yml`'s `build` job calls, with the release's target,
/// C toolchain and pinned Rust toolchain, and keeps the archive and its sidecar.
/// The workflow and the recipe therefore cannot drift: neither holds its own copy of
/// the build, check or package commands, and a moved pin fails this test.
#[test]
fn hgl_ai_recipe_builds_the_x86_64_linux_release_package() {
    use hgl_ai_build::recipe::{Need, StepTrigger};
    use hgl_ai_proto::build::Platform;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let r =
        Recipe::parse(&std::fs::read_to_string(dir.join("recipes/hgl-ai.toml")).unwrap()).unwrap();
    // Deleting a step needs a change here (the integration steps run at night only).
    assert_eq!(
        r.plan(Platform::Linux, None).unwrap().len(),
        82,
        "82 Linux steps in recipes/hgl-ai.toml"
    );
    let s = step_of(&r, "package-x86_64-unknown-linux-musl");
    assert_eq!(s.platforms.as_deref(), Some(&[Platform::Linux][..]));
    assert_eq!(
        s.on.as_deref(),
        Some(&[StepTrigger::Main, StepTrigger::Release][..])
    );
    assert_eq!(
        s.run_for(Platform::Linux).unwrap(),
        "bash ci/release-package.sh x86_64-unknown-linux-musl"
    );
    assert!(
        s.needs().contains(&Need::Tool("musl-gcc".into())),
        "the step names tool:musl-gcc, so a builder without it reports not run"
    );
    assert_eq!(
        s.env
            .get("CC_x86_64_unknown_linux_musl")
            .map(String::as_str),
        Some("musl-gcc")
    );
    let pin = release_toolchain();
    assert_eq!(
        s.env.get("RUSTUP_TOOLCHAIN").map(String::as_str),
        Some(pin.as_str()),
        "the recipe builds with the release's pinned toolchain"
    );
    for name in [
        "hgl-ai-*-x86_64-unknown-linux-musl.tar.gz",
        "hgl-ai-*-x86_64-unknown-linux-musl.tar.gz.sha256",
    ] {
        assert!(
            s.artifacts.iter().any(|a| a.ends_with(name)),
            "the step keeps {name} as an artifact: {:?}",
            s.artifacts
        );
    }

    // The step follows what the package is made of: a docs-only change skips it, and
    // every input that can change the binary or the archive selects it.
    let docs_only = selected(&r, Platform::Linux, &["docs/guide.md"]);
    assert!(
        !docs_only.iter().any(|n| n == &s.name),
        "a docs-only change skips the package step: {docs_only:?}"
    );
    for path in [
        "crates/hgl-ai/src/main.rs",
        "Cargo.lock",
        "ci/release-package.sh",
        "packaging/hgl-ai.rb.tmpl",
        "skill/SKILL.md",
        "docs/roles.md",
        "LICENSE",
        "README.md",
        "recipes/hgl-ai.toml",
        "release.toml",
        ".github/workflows/release.yml",
    ] {
        let picked = selected(&r, Platform::Linux, &[path]);
        assert!(
            picked.iter().any(|n| n == &s.name),
            "{path} selects the package step: {picked:?}"
        );
    }

    // Both callers run the one script; neither keeps its own copy of the commands.
    let workflow = std::fs::read_to_string(dir.join(".github/workflows/release.yml")).unwrap();
    assert!(
        workflow.contains(r#"bash ci/release-package.sh "$TARGET""#),
        "the release build job calls the script"
    );
    assert!(
        workflow.contains("CC_x86_64_unknown_linux_musl: musl-gcc"),
        "the release job sets the musl C toolchain the script requires"
    );
    for stale in [
        "cargo build --release --locked -p hgl-ai --target",
        "tar -czf",
        r#"sha256sum "$name.tar.gz""#,
    ] {
        assert!(
            !workflow.contains(stale),
            "release.yml keeps its own {stale:?}; the script holds it"
        );
    }
    let script = std::fs::read_to_string(dir.join("ci/release-package.sh")).unwrap();
    for command in [
        r#"cargo build --release --locked -p hgl-ai --target "$target""#,
        "file \"$bin\"",
        "\"$bin\" --version",
        "tar -czf \"$name.tar.gz\" \"$name\"",
        "sha256sum \"$name.tar.gz\"",
    ] {
        assert!(script.contains(command), "release-package.sh: {command}");
    }
}

/// `RUST_TOOLCHAIN` of release.yml's job environment: the release's Rust pin.
fn release_toolchain() -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/workflows/release.yml");
    let workflow = std::fs::read_to_string(p).unwrap();
    workflow
        .lines()
        .find_map(|l| l.trim().strip_prefix("RUST_TOOLCHAIN:"))
        .map(|v| v.trim().to_owned())
        .expect("release.yml names RUST_TOOLCHAIN")
}

/// hgl-ai#1555: hgl-compiler and hgl_core steps can overlap on native lanes.
/// The compiler workspace test keeps the default group, which the list checks
/// share with it (hgl-compiler#2694). A step that names
/// another's build-directory path needs its producer. Each Core check builds
/// its own hgl so it can start independently (#2191).
#[test]
fn hgl_compiler_and_core_steps_can_overlap() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let compiler_groups = [
        ("fmt", Some("lint")),
        ("check-lists", None),
        ("check-lists-pins", None),
        ("clippy", Some("lint")),
        ("check-analyser-layers", Some("core")),
        ("test", None),
        ("test-full", None),
        ("runtime-plain", Some("cpp-plain")),
        ("runtime-plain-test", Some("cpp-plain")),
        ("runtime-sanitize", Some("cpp-sanitize")),
        ("runtime-sanitize-test", Some("cpp-sanitize")),
        ("sdk-plain", Some("sdk")),
        ("sdk-full", Some("sdk")),
        ("sdk-sanitize", Some("sdk-sanitize")),
        ("sdk-sanitize-full", Some("sdk-sanitize")),
        ("build-tool-test", Some("core")),
        ("core-cases", Some("core")),
        ("core-doc-examples", Some("core-docs")),
        ("macos-runtime-plain", Some("cpp-plain")),
        ("macos-runtime-plain-test", Some("cpp-plain")),
        ("macos-runtime-sanitize", Some("cpp-sanitize")),
        ("macos-runtime-sanitize-test", Some("cpp-sanitize")),
        ("macos-sdk-plain", Some("sdk")),
        ("macos-sdk-full", Some("sdk")),
        ("macos-core-cases", Some("core")),
        ("macos-sdk-sanitize", Some("sdk-sanitize")),
        ("macos-sdk-sanitize-full", Some("sdk-sanitize")),
        ("macos-core-cases-sanitize", Some("core-sanitize")),
    ];
    let core_groups = [
        "rule-heads",
        "conformance-map",
        "script-tests",
        "compiler",
        "core-body-tests",
        "core-bodies",
        "conformance-rejections",
        "core-conformance-rejections",
        "conformance-cpp",
        "core-conformance-cpp",
        "core-run-output",
    ]
    .map(|n| (n, Some(n)));
    for (file, groups) in [
        ("hgl-compiler.toml", &compiler_groups[..]),
        ("hgl_core.toml", &core_groups[..]),
    ] {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../recipes")
            .join(file);
        let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(
            r.steps
                .iter()
                .map(|s| (s.name.as_str(), s.cargo_group.as_deref()))
                .collect::<Vec<_>>(),
            groups,
            "{file}: cargo groups"
        );
        let step_needs = |s: &hgl_ai_build::Step| -> Vec<String> {
            s.needs()
                .into_iter()
                .filter_map(|n| match n {
                    Need::Step(n) => Some(n),
                    _ => None,
                })
                .collect()
        };
        for s in &r.steps {
            for platform in [Platform::Linux, Platform::Macos] {
                if let Some(run) = s.run_for(platform)
                    && let Some((before, _)) = run.split_once("/debug/hgl\"")
                {
                    assert!(
                        before.contains("cargo build --locked") && before.contains("--bin hgl"),
                        "{file} {} must build its own hgl before running it",
                        s.name
                    );
                }
            }
        }
        let linux = r.plan(Platform::Linux, None).unwrap();
        let paths = |s: &hgl_ai_build::Step| {
            let run = s.run_for(Platform::Linux).unwrap();
            run.match_indices("$HGL_AI_BUILD_DIR/")
                .map(|(i, m)| {
                    run[i + m.len()..]
                        .split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)))
                        .next()
                        .unwrap()
                        .to_string()
                })
                .collect::<std::collections::BTreeSet<_>>()
        };
        for (i, s) in linux.iter().enumerate() {
            assert!(s.parallel_safe, "{file} {}", s.name);
            assert!(s.memory_per_job_mib.is_some(), "{file} {}", s.name);
            if s.name != "conformance-cpp" {
                assert!(!s.env.contains_key("CMAKE_BUILD_PARALLEL_LEVEL"));
            }
            for path in paths(s) {
                if let Some(first) = linux[..i].iter().find(|t| paths(t).contains(&path)) {
                    assert!(
                        step_needs(s).contains(&first.name),
                        "{file} {} reads {}'s $HGL_AI_BUILD_DIR/{path} without needing it",
                        s.name,
                        first.name
                    );
                }
            }
        }
    }
    let p =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl-compiler.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    let cache = |name: &str| {
        step_of(&r, name)
            .env
            .get("HGL_NATIVE_CACHE")
            .or(r.env.get("HGL_NATIVE_CACHE"))
            .cloned()
    };
    assert_ne!(cache("sdk-plain"), cache("sdk-sanitize"));
    assert_ne!(cache("core-doc-examples"), cache("core-cases"));
    let docs = step_of(&r, "core-doc-examples");
    assert!(docs.needs().contains(&Need::Tool("g++-15".into())));
    assert!(
        docs.run_for(Platform::Linux)
            .unwrap()
            .contains(r#""${CARGO_TARGET_DIR:-target}/debug/hgl" test spec/hgl_core/hgl --target"#)
    );
    for name in [
        "core-doc-examples",
        "macos-core-cases",
        "macos-sdk-sanitize",
        "macos-core-cases-sanitize",
    ] {
        let step = step_of(&r, name);
        assert!(
            !step.needs().iter().any(|n| matches!(n, Need::Step(_))),
            "{name} must be ready for admission at gate start"
        );
    }
    let mac = r.plan(Platform::Macos, None).unwrap();
    for s in mac {
        assert!(s.parallel_safe, "{}", s.name);
        assert!(s.memory_per_job_mib.is_some(), "{}", s.name);
        for key in [
            "CARGO_BUILD_JOBS",
            "CMAKE_BUILD_PARALLEL_LEVEL",
            "RUST_TEST_THREADS",
        ] {
            assert!(!s.env.contains_key(key), "{} pins {key}", s.name);
        }
        if s.name == "macos-sdk-sanitize" {
            let script = s.run_for(Platform::Macos).unwrap();
            assert!(script.contains("CMAKE_BUILD_PARALLEL_LEVEL=$((jobs / cases))"));
        }
    }
    let caches = [
        "test",
        "macos-sdk-plain",
        "macos-sdk-sanitize",
        "macos-core-cases",
        "macos-core-cases-sanitize",
    ]
    .map(cache);
    assert_eq!(
        caches
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        5
    );
}

#[path = "support/pathspec.rs"]
mod pathspec;
