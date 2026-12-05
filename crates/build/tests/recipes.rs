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

/// hgl-ai#692 review: Linux steps use the cmake and ninja `deps` provisions, so no
/// Linux step may need them on the host PATH (that made `configure` not-run on a
/// host without them). macOS and Windows still check their host tools.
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
    let configure = mac.iter().find(|s| s.name == "configure-host").unwrap();
    assert!(
        host_tool(configure),
        "macos: configure-host checks host tools"
    );
    for p in [Platform::Macos, Platform::Windows] {
        let plan = r.plan(p, None).unwrap();
        assert!(plan.iter().all(|s| s.name != "deps"), "{p}: no deps step");
    }
}

/// hgl-ai#636: macOS steps have no network, and AppleClang has no C++20 TZDB. So
/// configure-host gets date/tz and Catch2 as staged sources, at the directory each
/// archive unpacks to, and does not use sccache, which cannot write under the step
/// profile.
#[test]
fn hgraph_macos_configure_reads_staged_sources() {
    use hgl_ai_build::recipe::{Need, source_var};
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let configure = r.steps.iter().find(|s| s.name == "configure-host").unwrap();
    let run = configure.run_for(Platform::Macos).unwrap();
    assert!(run.contains("-DHGRAPH_ENABLE_COMPILER_CACHE=OFF"), "{run}");
    for (name, cmake, top) in [("date", "DATE", "date-"), ("catch2", "CATCH2", "Catch2-")] {
        let src = r.sources.iter().find(|s| s.name == name).unwrap();
        let tag = src
            .url
            .rsplit_once("/v")
            .unwrap()
            .1
            .trim_end_matches(".tar.gz");
        let want = format!(
            "-DFETCHCONTENT_SOURCE_DIR_{cmake}=\"${}/{top}{tag}\"",
            source_var(name)
        );
        assert!(run.contains(&want), "{want}: {run}");
        assert!(configure.needs().contains(&Need::Source(name.into())));
    }
    for p in [Platform::Linux, Platform::Windows] {
        assert!(!configure.applies(p), "{p}");
    }
}

/// hgl-ai#636: win128 found no C++ compiler: a step started outside the Visual Studio
/// developer environment. Every Windows step enters it through the builder's wrapper.
#[test]
fn hgraph_windows_steps_use_the_msvc_environment() {
    use hgl_ai_build::recipe::Need;
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let plan = r.plan(Platform::Windows, None).unwrap();
    let names: Vec<_> = plan.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "configure-msvc",
            "build-msvc",
            "test-msvc",
            "wheel-msvc",
            "wheel-test-msvc"
        ]
    );
    for s in &plan {
        let run = s.run_for(Platform::Windows).unwrap();
        // wheel-test-msvc compiles nothing: it installs and runs the built wheel.
        if s.name != "wheel-test-msvc" {
            assert!(run.contains("msvc-cmake.cmd "), "{}: {run}", s.name);
        }
        assert!(
            !run.contains("ctest ") && !run.starts_with("cmake "),
            "{}: {run}",
            s.name
        );
    }
    assert!(plan[0].needs().contains(&Need::Tool("msvc-cmake".into())));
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
        &names[names.len() - 2..],
        ["wheel-macos", "wheel-test-macos"]
    );
    let wheel = r.steps.iter().find(|s| s.name == "wheel-macos").unwrap();
    let run = wheel.run_for(Platform::Macos).unwrap();
    for flag in [
        "MACOSX_DEPLOYMENT_TARGET=26.0",
        "-DCMAKE_OSX_DEPLOYMENT_TARGET=26.0",
        "-DHGRAPH_WARNINGS_AS_ERRORS=ON",
        "-DHGRAPH_ENABLE_COMPILER_CACHE=OFF",
        "-DFETCHCONTENT_FULLY_DISCONNECTED=ON",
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
    assert!(wheel.needs().contains(&Need::Tool("uv".into())));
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

/// hgl-ai#1101: the Linux plan is the one it was; the new steps are for the other two.
#[test]
fn hgraph_linux_plan_has_no_macos_or_windows_wheel_steps() {
    use hgl_ai_proto::build::Platform;
    let r = hgraph();
    let names: Vec<_> = r
        .plan(Platform::Linux, None)
        .unwrap()
        .iter()
        .map(|s| s.name.clone())
        .collect();
    assert_eq!(
        names,
        [
            "deps",
            "configure",
            "build",
            "test",
            "asan-configure",
            "asan-build",
            "asan-test",
            "wheel",
            "wheel-test"
        ]
    );
}
