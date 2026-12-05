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
    assert_eq!(names, ["configure-msvc", "build-msvc", "test-msvc"]);
    for s in &plan {
        let run = s.run_for(Platform::Windows).unwrap();
        assert!(run.contains("msvc-cmake.cmd "), "{}: {run}", s.name);
        assert!(
            !run.contains("ctest ") && !run.starts_with("cmake "),
            "{}: {run}",
            s.name
        );
    }
    assert!(plan[0].needs().contains(&Need::Tool("msvc-cmake".into())));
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
            "clippy",
            "test",
            "runtime-plain",
            "runtime-plain-test",
            "runtime-sanitize",
            "runtime-sanitize-test",
            "sdk-plain",
            "sdk-sanitize",
            "build-tool-test",
            "core-cases",
            "core-doc-examples"
        ]
    );
    assert!(
        !linux
            .iter()
            .find(|s| s.name == "test")
            .unwrap()
            .run_for(Platform::Linux)
            .unwrap()
            .contains("opt-level"),
        "linux test keeps ci.yml's command"
    );

    let mac = r.plan(Platform::Macos, None).unwrap();
    assert_eq!(
        mac.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        [
            "fmt",
            "clippy",
            "test",
            "macos-runtime-plain",
            "macos-runtime-plain-test",
            "macos-runtime-sanitize",
            "macos-runtime-sanitize-test",
            "macos-sdk-plain",
            "macos-core-cases",
            "macos-sdk-sanitize",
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
        "macos-core-cases",
        "macos-sdk-sanitize",
        "macos-core-cases-sanitize",
    ];
    for s in &mac[3..] {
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

    // The SDK tests (--test cpp -- --ignored --test-threads=4) and core's
    // cases, plain and sanitized; the sanitized run has its own native cache.
    let sdk_plain = mac.iter().find(|s| s.name == "macos-sdk-plain").unwrap();
    let sdk_san = mac.iter().find(|s| s.name == "macos-sdk-sanitize").unwrap();
    for (s, sanitized) in [(sdk_plain, false), (sdk_san, true)] {
        let run = s.run_for(Platform::Macos).unwrap();
        assert!(
            run.contains("--test cpp --message-format=json -- --ignored --test-threads=4"),
            "{run}"
        );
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
    assert!(cases_run.contains("cargo build --locked"), "{cases_run}");
    assert!(cases_run.contains("--bin hgl"), "{cases_run}");
    assert!(
        cases_run.contains(r#"check-core "${CARGO_TARGET_DIR:-target}/debug/hgl" spec/hgl_core"#),
        "{cases_run}"
    );
    assert_eq!(cases.env.get("HGL_CPP_FLAGS"), Some(&"".to_string()));
    assert!(
        cases_san
            .needs()
            .contains(&Need::Step("macos-core-cases".into())),
        "the sanitized core cases reuse the hgl binary macos-core-cases built"
    );
    let san_run = cases_san.run_for(Platform::Macos).unwrap();
    assert!(
        !san_run.contains("cargo build"),
        "the job does not rebuild hgl: {san_run}"
    );
    assert_eq!(
        cases_san.env.get("HGL_CPP_FLAGS"),
        Some(&sanitize_flags.to_string())
    );
    assert_eq!(
        cases_san.env.get("HGL_NATIVE_CACHE"),
        Some(&"$HGL_AI_BUILD_DIR/native-sanitize".to_string())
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
    let choose = r#"export HGL_HGRAPH_SDK="$HGL_SDK_HGRAPH_SDKS/hgraph-sdk-$(cat HGRAPH_TAG)"; [ -f "$HGL_HGRAPH_SDK/hgl-sdk.txt" ] || { echo "no hgraph SDK $(cat HGRAPH_TAG) under $HGL_SDK_HGRAPH_SDKS" >&2; exit 1; }"#;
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
    assert_eq!(seen, 12, "the six Linux and six macOS SDK steps");
}
