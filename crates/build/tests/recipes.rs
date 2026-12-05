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

fn hgraph() -> Recipe {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgraph.toml");
    Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap()
}

/// hgl-ai#976: the plugin's gate is the four Gradle tasks on JDK 25. The recipe
/// sets `JAVA_HOME` from the builder account's stable user-local install, so the
/// builder needs no service environment or `[builder.sdk]` entry.
/// hgl-ai#978: a compiler step runs the plugin's tracked compiler script and
/// leaves `HGL_TEST_CLI`, `HGL_HGRAPH_SDK` and `HGL_HGRAPH_DEPS` for the Gradle
/// step, which is what makes the four opt-in process classes run.
#[test]
fn jetbrains_plugin_recipe_runs_the_gradle_gate_on_jdk_25() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../recipes/hgl_jetbrains_plugin.toml");
    let r = Recipe::parse(&std::fs::read_to_string(p).unwrap()).unwrap();
    assert_eq!(r.repo, "hgl_jetbrains_plugin");
    let plan = r.plan(Platform::Linux, None).unwrap();
    assert_eq!(
        plan.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["compiler", "gradle"]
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
    let needs = plan[0].needs();
    for tool in ["cargo", "git", "g++-15", "micromamba"] {
        assert!(
            needs
                .iter()
                .any(|n| matches!(n, Need::Tool(t) if t == tool)),
            "compiler does not need tool:{tool}"
        );
    }

    let run = plan[1].run_for(Platform::Linux).unwrap();
    assert!(
        run.contains(r#"JAVA_HOME="${HGL_SDK_JAVA:-$HOME/.jdks/temurin-25}""#),
        "{run}"
    );
    assert!(run.contains(r#"*'"25.'*)"#), "{run}");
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
        plan[1]
            .needs()
            .iter()
            .any(|n| matches!(n, Need::Step(s) if s == "compiler")),
        "gradle does not need the compiler step"
    );
}

/// hgl-ai#1101 (owner ruling, 5 Dec): the recipe requires the release wheel, its Python
/// 3.12 suite and the five extension wheels on every platform (the extensions tested on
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
            "sdist",
            "ext-wheels",
            "ext-test"
        ]
    );
    assert_eq!(
        names(Platform::Macos),
        ["wheel-macos", "wheel-test-macos", "ext-wheels-macos"]
    );
    assert_eq!(
        names(Platform::Windows),
        ["wheel-msvc", "wheel-test-msvc", "ext-wheels-msvc"]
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
    let wheel = r.steps.iter().find(|s| s.name == "wheel-msvc").unwrap();
    let run = wheel.run_for(Platform::Windows).unwrap();
    let env = run
        .find("msvc-cmake.cmd -E environment")
        .expect("adopts it");
    let build = run.find("-m build --wheel").expect("builds the wheel");
    assert!(env < build, "the environment is adopted before the build");
    assert!(
        !run.contains("ctest ") && !run.starts_with("cmake "),
        "{run}"
    );
    assert!(wheel.needs().contains(&Need::Tool("msvc-cmake".into())));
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
    assert_eq!(
        &names[names.len() - 3..],
        ["wheel-macos", "wheel-test-macos", "ext-wheels-macos"]
    );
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
    let wheel = r.steps.iter().find(|s| s.name == "wheel-msvc").unwrap();
    let run = wheel.run_for(Platform::Windows).unwrap();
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
    for s in [
        wheel,
        r.steps
            .iter()
            .find(|s| s.name == "wheel-test-msvc")
            .unwrap(),
    ] {
        let run = s.run_for(Platform::Windows).unwrap();
        let path = run
            .find("$env:PATH = \"$env:USERPROFILE\\.local\\bin;$env:PATH\"")
            .unwrap_or_else(|| panic!("{}: uv's directory goes first on PATH", s.name));
        assert!(
            path < run.find("uv ").unwrap(),
            "{}: before the first uv",
            s.name
        );
        assert!(!s.needs().contains(&Need::Tool("uv".into())), "{}", s.name);
    }
    let test = r
        .steps
        .iter()
        .find(|s| s.name == "wheel-test-msvc")
        .unwrap();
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

/// hgl-ai#1101: the owner's choice "build the extensions but only test on one platform
/// for now". All three platforms build and audit the five extension wheels, with
/// persistence before fabric; only Linux runs their suites; the source distributions
/// are built on Linux. The macOS build is offline: every fetched dependency is a staged
/// source at the directory its archive unpacks to.
#[test]
fn hgraph_extensions_are_built_everywhere_and_tested_on_linux() {
    use hgl_ai_build::recipe::{Need, source_var};
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let step = |n: &str| r.steps.iter().find(|s| s.name == n).unwrap();
    for (name, p, core) in [
        ("ext-wheels", Platform::Linux, "wheel"),
        ("ext-wheels-macos", Platform::Macos, "wheel-macos"),
        ("ext-wheels-msvc", Platform::Windows, "wheel-msvc"),
    ] {
        let s = step(name);
        let run = s.run_for(p).unwrap();
        assert!(
            run.contains("for p in kafka analytics web persistence fabric")
                || run.contains(
                    "foreach ($p in \"kafka\", \"analytics\", \"web\", \"persistence\", \"fabric\")"
                ),
            "{name}: all five, persistence before fabric"
        );
        for want in [
            "abi3audit",
            "audit_distribution.py",
            "--no-isolation",
            "CMAKE_PREFIX_PATH",
        ] {
            assert!(run.contains(want), "{name}: {want}");
        }
        assert!(!run.contains("pytest"), "{name}: builds, does not test");
        assert!(s.needs().contains(&Need::Step(core.into())), "{name}");
        for other in [Platform::Linux, Platform::Macos, Platform::Windows] {
            assert_eq!(s.applies(other), other == p, "{name}: {other}");
        }
    }
    for (name, p, tag) in [
        ("ext-wheels", Platform::Linux, "linux_x86_64"),
        ("ext-wheels-macos", Platform::Macos, "macosx_26_0_arm64"),
        ("ext-wheels-msvc", Platform::Windows, "win_amd64"),
    ] {
        assert!(
            step(name).run_for(p).unwrap().contains(tag),
            "{name}: {tag}"
        );
    }
    // Linux web links the release's pinned private static OpenSSL, not the host's.
    let run = step("ext-wheels").run_for(Platform::Linux).unwrap();
    assert!(run.contains("openssl-3.5.9.tar.gz"), "{run}");
    assert!(
        run.contains("603f5602e2eef00d77fbd429d34dcd5822bb301757a1bc9cdb24c670f1eb859a"),
        "{run}"
    );
    assert!(run.contains("if [ \"$p\" = web ]"), "{run}");
    // Tests: Linux only, one suite per package.
    let test = step("ext-test");
    let run = test.run_for(Platform::Linux).unwrap();
    assert!(run.contains("-m \"not wip and not integration\""), "{run}");
    assert!(
        run.contains("for p in kafka analytics web persistence fabric"),
        "{run}"
    );
    assert!(test.needs().contains(&Need::Step("ext-wheels".into())));
    assert!(!test.applies(Platform::Macos) && !test.applies(Platform::Windows));
    // Sdists: Linux only, core and the five extensions.
    let sdist = step("sdist");
    let run = sdist.run_for(Platform::Linux).unwrap();
    assert!(
        run.contains("for p in kafka analytics persistence fabric web"),
        "{run}"
    );
    assert!(run.contains("python -m build --sdist"), "{run}");
    assert!(!sdist.applies(Platform::Macos) && !sdist.applies(Platform::Windows));
    // macOS: offline, so each fetched dependency is a staged source.
    let mac = step("ext-wheels-macos");
    let run = mac.run_for(Platform::Macos).unwrap();
    for flag in [
        "-DFETCHCONTENT_FULLY_DISCONNECTED=ON",
        "-DHGRAPH_WEB_FORCE_FETCH_DEPENDENCIES=ON",
        "-DCMAKE_DISABLE_FIND_PACKAGE_boost_math=ON",
    ] {
        assert!(run.contains(flag), "{flag}");
    }
    for (name, cmake, dir) in [
        ("librdkafka", "LIBRDKAFKA", "librdkafka-2.15.0"),
        ("curl", "CURL", "curl-curl-8_11_1"),
        ("curl", "HGRAPH_PERSISTENCE_CURL", "curl-curl-8_11_1"),
        ("nghttp2", "NGHTTP2", "nghttp2-1.64.0"),
        ("boost", "BOOST", "boost-1.87.0"),
        ("boost-math", "BOOST_MATH", "math-boost-1.91.0"),
    ] {
        let want = format!(
            "-DFETCHCONTENT_SOURCE_DIR_{cmake}=${}/{dir}",
            source_var(name)
        );
        assert!(run.contains(&want), "{want}");
        assert!(mac.needs().contains(&Need::Source(name.into())), "{name}");
    }
    // Windows: the developer environment, and uv's directory first on PATH.
    let win = step("ext-wheels-msvc").run_for(Platform::Windows).unwrap();
    assert!(win.contains("msvc-cmake.cmd -E environment"), "{win}");
    assert!(
        win.starts_with("$env:PATH = \"$env:USERPROFILE\\.local\\bin;$env:PATH\""),
        "{win}"
    );
}
